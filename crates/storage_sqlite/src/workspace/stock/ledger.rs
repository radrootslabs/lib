//! Bounded multipart operation framing for the multi-pool native ledger.
//! Framing authenticates original storage bytes; family-specific admission
//! must independently validate every business or physical effect.
use super::*;
use radroots_domain::{ActorRef, CheckpointDigest, CommandDigest, OperationId, PoolId};
use radroots_storage::command::OperationError;
use sha2::{Digest, Sha256};
use sqlx::Row;
use zeroize::Zeroizing;

pub(super) const BODY_MAX_BYTES: usize = 256 * 1024;
const PART_BYTES: usize = 16 * 1024;
const MAX_PARTS: usize = BODY_MAX_BYTES / PART_BYTES;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Family {
    Inventory,
    Consent,
    Acceptance,
    SigningPlan,
    SigningClaim,
    SigningEvidence,
    Installation,
    AbortedPreparation,
    OriginalUnissued,
    ReplayAdmission,
    Envelope,
    DeliveryAttempt,
    DeliveryObservation,
    RewrapAdmission,
    RewrappedEnvelope,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Header {
    pub version: u8,
    pub family: Family,
    #[serde(deserialize_with = "super::object")]
    pub namespace: SellerAuthoritySelection,
    pub actor: ActorRef,
    pub operation: OperationId,
    pub digest: CommandDigest,
    pub transaction: TransactionId,
    pub revision: Sequence,
    #[serde(deserialize_with = "super::required_nullable")]
    pub previous: Option<CheckpointDigest>,
    pub head: CheckpointDigest,
    #[serde(deserialize_with = "super::required_nullable")]
    pub pool: Option<PoolId>,
    #[serde(deserialize_with = "super::required_nullable")]
    pub order: Option<radroots_domain::OrderId>,
    #[serde(deserialize_with = "super::required_nullable")]
    pub related_operation: Option<OperationId>,
    #[serde(deserialize_with = "super::required_nullable")]
    pub subject_grant: Option<GrantId>,
    pub bytes: u32,
    pub parts: u8,
    pub body_digest: [u8; 32],
}
impl Header {
    /// A later row in the same original operation and order. Each reader also
    /// checks its own actor, grant and protected reference requirements.
    pub fn continues_order(&self, original: &Self) -> bool {
        self.related_operation == original.related_operation
            && self.order == original.order
            && self.digest == original.digest
            && self.revision > original.revision
    }

    pub fn validate(
        &self,
        input: &AttachmentInput,
        operation: OperationId,
    ) -> Result<(), OperationError> {
        if self.version != 5
            || !self.namespace.matches_attachment(input)
            || self.actor.participant() != input.participant()
            || self.actor.role() != radroots_domain::ActorRole::Seller
            || self.actor.organization().is_some()
            || self.actor.grant_id().is_none()
            || self.operation != operation
            || self.revision.get() == 0
            || (self.revision.get() == 1) != self.previous.is_none()
            || (self.family == Family::Inventory) != self.pool.is_some()
            || (self.family == Family::Inventory) != self.order.is_none()
            || matches!(
                self.family,
                Family::Consent
                    | Family::SigningPlan
                    | Family::SigningClaim
                    | Family::SigningEvidence
                    | Family::Installation
                    | Family::AbortedPreparation
                    | Family::OriginalUnissued
                    | Family::ReplayAdmission
                    | Family::Envelope
                    | Family::DeliveryAttempt
                    | Family::DeliveryObservation
                    | Family::RewrappedEnvelope
                    | Family::RewrapAdmission
            ) != self.related_operation.is_some()
            || (self.family == Family::Consent) != self.subject_grant.is_some()
            || self.bytes == 0
            || self.bytes as usize > BODY_MAX_BYTES
            || usize::from(self.parts) != (self.bytes as usize).div_ceil(PART_BYTES)
        {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
}

pub(super) struct Prepared {
    pub protected: Vec<u8>,
    parts: Vec<Vec<u8>>,
    pub(super) header: Header,
}
pub(super) struct Retained {
    pub header: Header,
    pub body: Zeroizing<Vec<u8>>,
    pub protected: Vec<u8>,
    pub parts_witness: [u8; 32],
}
impl Retained {
    pub(super) async fn confirm_frame(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(), OperationError> {
        confirm_header(connection, &self.header, &self.protected).await?;
        confirm_parts(
            connection,
            self.header.actor,
            self.header.operation,
            self.parts_witness,
            self.header.parts,
        )
        .await
    }

    pub(super) async fn confirm_movements(
        &self,
        connection: &mut SqliteConnection,
        expected: &[MovementWitness],
    ) -> Result<(), OperationError> {
        let actor = self.header.actor.participant();
        let operation = self.header.operation;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM stock_movements WHERE actor=? AND operation_id=?",
        )
        .bind(actor.as_bytes().as_slice())
        .bind(operation.as_bytes().as_slice())
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
        if count != expected.len() as i64 {
            return Err(OperationError::RecoveryRequired);
        }
        for movement in expected {
            let matched: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM stock_movements WHERE movement_id=? AND actor=? AND grant_id=? AND operation_id=? AND pool_id=? AND protected=?",
            )
            .bind(movement.id.as_slice())
            .bind(actor.as_bytes().as_slice())
            .bind(movement.grant.as_bytes().as_slice())
            .bind(operation.as_bytes().as_slice())
            .bind(movement.pool.as_bytes().as_slice())
            .bind(&movement.protected)
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| OperationError::RecoveryRequired)?;
            if matched != 1 {
                return Err(OperationError::RecoveryRequired);
            }
        }
        Ok(())
    }
}

fn part_id(actor: ActorRef, operation: OperationId, part: u8) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.operation_part_key.v1\0");
    hash.update(actor.participant().as_bytes());
    hash.update(operation.as_bytes());
    hash.update([part]);
    hash.finalize().into()
}
fn part_hash() -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.operation_parts_snapshot.v1\0");
    hash
}
fn hash_part(hash: &mut Sha256, part: u8, grant: &[u8; 32], protected: &[u8]) {
    hash.update([part]);
    hash.update(grant);
    hash.update((protected.len() as u64).to_be_bytes());
    hash.update(protected);
}

pub(super) async fn prepare(
    crypto: &WorkspaceCrypto,
    input: &AttachmentInput,
    mut header: Header,
    body: &[u8],
) -> Result<Prepared, OperationError> {
    if body.is_empty() || body.len() > BODY_MAX_BYTES {
        return Err(WorkspaceError::Capacity.into());
    }
    header.bytes = body.len() as u32;
    header.parts = body.len().div_ceil(PART_BYTES) as u8;
    header.body_digest = Sha256::digest(body).into();
    header.validate(input, header.operation)?;
    let mut parts = Vec::with_capacity(usize::from(header.parts));
    for (index, clear) in body.chunks(PART_BYTES).enumerate() {
        parts.push(
            crypto
                .seal_stock_record(
                    input,
                    "operation_part",
                    &part_id(header.actor, header.operation, index as u8),
                    clear,
                )
                .await?,
        );
    }
    let clear =
        Zeroizing::new(serde_json::to_vec(&header).map_err(|_| OperationError::StorageFailure)?);
    if clear.len() > PART_BYTES {
        return Err(WorkspaceError::Capacity.into());
    }
    let protected = crypto
        .seal_stock_record_for_catalog(input, "operation", header.operation.as_bytes(), 7, &clear)
        .await?;
    Ok(Prepared {
        protected,
        parts,
        header,
    })
}
pub(super) fn require_single_insert(
    result: Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error>,
) -> Result<(), OperationError> {
    match result {
        Ok(inserted) if inserted.rows_affected() == 1 => Ok(()),
        _ => Err(OperationError::StorageFailure),
    }
}

impl Prepared {
    pub async fn insert_record(
        &self,
        connection: &mut SqliteConnection,
    ) -> Result<(), OperationError> {
        let h = &self.header;
        let grant = h.actor.grant_id().ok_or(OperationError::RecoveryRequired)?;
        let inserted = sqlx::query(
            "INSERT INTO stock_operations(
                actor,grant_id,operation_id,command_digest,transaction_id,pool_id,revision,
                chain_head,protected,family,order_id,related_operation,subject_grant
             ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(h.actor.participant().as_bytes().as_slice())
        .bind(grant.as_bytes().as_slice())
        .bind(h.operation.as_bytes().as_slice())
        .bind(h.digest.as_bytes().as_slice())
        .bind(h.transaction.as_bytes().as_slice())
        .bind(h.pool.map(|value| value.as_bytes().to_vec()))
        .bind(h.revision.get() as i64)
        .bind(h.head.as_bytes().as_slice())
        .bind(&self.protected)
        .bind(h.family.code())
        .bind(h.order.map(|value| value.as_bytes().to_vec()))
        .bind(h.related_operation.map(|value| value.as_bytes().to_vec()))
        .bind(h.subject_grant.map(|value| value.as_bytes().to_vec()))
        .execute(&mut *connection)
        .await;
        require_single_insert(inserted)?;
        self.insert_parts(connection, h.actor, h.operation).await
    }
    /// Called only within the existing owner's SQL transaction. Protection and
    /// provider callbacks have already completed before entering this method.
    async fn insert_parts(
        &self,
        connection: &mut SqliteConnection,
        actor: ActorRef,
        operation: OperationId,
    ) -> Result<(), OperationError> {
        let grant = actor.grant_id().ok_or(OperationError::RecoveryRequired)?;
        for (index, protected) in self.parts.iter().enumerate() {
            let inserted = sqlx::query("INSERT INTO stock_operation_parts(actor,grant_id,operation_id,part,protected) VALUES(?,?,?,?,?)")
                .bind(actor.participant().as_bytes().as_slice())
                .bind(grant.as_bytes().as_slice())
                .bind(operation.as_bytes().as_slice())
                .bind(index as i64)
                .bind(protected)
                .execute(&mut *connection)
                .await;
            require_single_insert(inserted)?;
        }
        Ok(())
    }
}

pub(super) async fn read(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    operation: OperationId,
) -> Result<Option<Retained>, OperationError> {
    let row=sqlx::query("SELECT grant_id,command_digest,transaction_id,pool_id,revision,chain_head,CASE WHEN length(protected) BETWEEN 1 AND 262144 THEN protected END,family,order_id,related_operation,subject_grant FROM stock_operations WHERE actor=? AND operation_id=?")
        .bind(input.participant().as_bytes().as_slice()).bind(operation.as_bytes().as_slice())
        .fetch_optional(&mut *connection).await.map_err(|_|OperationError::RecoveryRequired)?;
    let Some(row) = row else { return Ok(None) };
    let protected: Vec<u8> = row
        .try_get::<Option<Vec<u8>>, _>(6)
        .map_err(|_| OperationError::RecoveryRequired)?
        .ok_or(OperationError::RecoveryRequired)?;
    let clear = crypto
        .open_stock_record_for_catalog(input, "operation", operation.as_bytes(), 7, &protected)
        .await?;
    let header: Header = clear.expose_secret(|bytes| super::closed_record(bytes))?;
    header.validate(input, operation)?;
    let grant: Vec<u8> = row
        .try_get(0)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let digest: Vec<u8> = row
        .try_get(1)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let transaction: Vec<u8> = row
        .try_get(2)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let pool: Option<Vec<u8>> = row
        .try_get(3)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let revision: i64 = row
        .try_get(4)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let head: Vec<u8> = row
        .try_get(5)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let family: i64 = row
        .try_get(7)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let order: Option<Vec<u8>> = row
        .try_get(8)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let related: Option<Vec<u8>> = row
        .try_get(9)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let subject: Option<Vec<u8>> = row
        .try_get(10)
        .map_err(|_| OperationError::RecoveryRequired)?;
    if header
        .actor
        .grant_id()
        .map(|value| value.as_bytes().to_vec())
        != Some(grant)
        || digest != header.digest.as_bytes()
        || transaction != header.transaction.as_bytes()
        || pool != header.pool.map(|value| value.as_bytes().to_vec())
        || revision <= 0
        || revision as u64 != header.revision.get()
        || head != header.head.as_bytes()
        || family != header.family.code()
        || order != header.order.map(|value| value.as_bytes().to_vec())
        || subject != header.subject_grant.map(|value| value.as_bytes().to_vec())
        || related
            != header
                .related_operation
                .map(|value| value.as_bytes().to_vec())
    {
        return Err(OperationError::RecoveryRequired);
    }
    let mut body = Zeroizing::new(Vec::with_capacity(header.bytes as usize));
    let mut witness = part_hash();
    for index in 0..header.parts {
        let protected = read_part(connection, header.actor, operation, index).await?;
        hash_part(
            &mut witness,
            index,
            header
                .actor
                .grant_id()
                .ok_or(OperationError::RecoveryRequired)?
                .as_bytes(),
            &protected,
        );
        let clear = crypto
            .open_stock_record(
                input,
                "operation_part",
                &part_id(header.actor, operation, index),
                &protected,
            )
            .await?;
        clear.expose_secret(|bytes| {
            let expected = if index + 1 == header.parts {
                header.bytes as usize - usize::from(index) * PART_BYTES
            } else {
                PART_BYTES
            };
            if bytes.len() != expected {
                return Err(OperationError::RecoveryRequired);
            }
            body.extend_from_slice(bytes);
            Ok(())
        })?;
    }
    if body.len() != header.bytes as usize
        || <[u8; 32]>::from(Sha256::digest(body.as_slice())) != header.body_digest
    {
        return Err(OperationError::RecoveryRequired);
    }
    let parts_witness = witness.finalize().into();
    confirm_parts(
        connection,
        header.actor,
        operation,
        parts_witness,
        header.parts,
    )
    .await?;
    Ok(Some(Retained {
        header,
        body,
        protected,
        parts_witness,
    }))
}
impl Family {
    pub const fn code(self) -> i64 {
        match self {
            Self::Inventory => 0,
            Self::Consent => 1,
            Self::Acceptance => 2,
            Self::SigningPlan => 3,
            Self::SigningClaim => 4,
            Self::SigningEvidence => 5,
            Self::Installation => 6,
            Self::AbortedPreparation => 7,
            Self::OriginalUnissued => 8,
            Self::ReplayAdmission => 9,
            Self::Envelope => 10,
            Self::DeliveryAttempt => 11,
            Self::DeliveryObservation => 12,
            Self::RewrapAdmission => 13,
            Self::RewrappedEnvelope => 14,
        }
    }
}
pub(super) async fn confirm_header(
    connection: &mut SqliteConnection,
    header: &Header,
    protected: &[u8],
) -> Result<(), OperationError> {
    let matched:i64=sqlx::query_scalar("SELECT count(*) FROM stock_operations WHERE actor=? AND grant_id=? AND operation_id=? AND command_digest=? AND transaction_id=? AND pool_id IS ? AND revision=? AND chain_head=? AND protected=? AND family=? AND order_id IS ? AND related_operation IS ? AND subject_grant IS ?")
        .bind(header.actor.participant().as_bytes().as_slice())
        .bind(header.actor.grant_id().ok_or(OperationError::RecoveryRequired)?.as_bytes().as_slice())
        .bind(header.operation.as_bytes().as_slice()).bind(header.digest.as_bytes().as_slice())
        .bind(header.transaction.as_bytes().as_slice()).bind(header.pool.map(|v|v.as_bytes().to_vec()))
        .bind(header.revision.get() as i64).bind(header.head.as_bytes().as_slice()).bind(protected)
        .bind(header.family.code()).bind(header.order.map(|v|v.as_bytes().to_vec()))
        .bind(header.related_operation.map(|v|v.as_bytes().to_vec())).bind(header.subject_grant.map(|v|v.as_bytes().to_vec())).fetch_one(connection).await.map_err(|_|OperationError::RecoveryRequired)?;
    if matched != 1 {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}
async fn read_part(
    connection: &mut SqliteConnection,
    actor: ActorRef,
    operation: OperationId,
    part: u8,
) -> Result<Vec<u8>, OperationError> {
    let row=sqlx::query("SELECT grant_id,protected FROM stock_operation_parts WHERE actor=? AND operation_id=? AND part=? AND length(protected) BETWEEN 1 AND 262144")
        .bind(actor.participant().as_bytes().as_slice()).bind(operation.as_bytes().as_slice()).bind(i64::from(part))
        .fetch_optional(connection).await.map_err(|_|OperationError::RecoveryRequired)?.ok_or(OperationError::RecoveryRequired)?;
    let grant: Vec<u8> = row
        .try_get(0)
        .map_err(|_| OperationError::RecoveryRequired)?;
    if grant
        != actor
            .grant_id()
            .ok_or(OperationError::RecoveryRequired)?
            .as_bytes()
    {
        return Err(OperationError::RecoveryRequired);
    }
    row.try_get(1).map_err(|_| OperationError::RecoveryRequired)
}
pub(super) async fn confirm_parts(
    connection: &mut SqliteConnection,
    actor: ActorRef,
    operation: OperationId,
    expected: [u8; 32],
    parts: u8,
) -> Result<(), OperationError> {
    if parts == 0 || usize::from(parts) > MAX_PARTS {
        return Err(OperationError::RecoveryRequired);
    }
    let (count, actual) = raw_parts_witness(
        connection,
        actor.participant().as_bytes(),
        operation.as_bytes(),
    )
    .await?;
    if count != parts || actual != expected {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}
pub(super) async fn raw_parts_witness(
    connection: &mut SqliteConnection,
    actor: &[u8; 32],
    operation: &[u8; 32],
) -> Result<(u8, [u8; 32]), OperationError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM stock_operation_parts WHERE actor=? AND operation_id=?",
    )
    .bind(actor.as_slice())
    .bind(operation.as_slice())
    .fetch_one(&mut *connection)
    .await
    .map_err(|_| OperationError::RecoveryRequired)?;
    if count <= 0 || count > MAX_PARTS as i64 {
        return Err(OperationError::RecoveryRequired);
    }
    let mut hash = part_hash();
    for part in 0..count {
        let row=sqlx::query("SELECT grant_id,protected FROM stock_operation_parts WHERE actor=? AND operation_id=? AND part=? AND length(protected) BETWEEN 1 AND 262144")
            .bind(actor.as_slice()).bind(operation.as_slice()).bind(part).fetch_optional(&mut *connection).await.map_err(|_|OperationError::RecoveryRequired)?.ok_or(OperationError::RecoveryRequired)?;
        let grant: Vec<u8> = row
            .try_get(0)
            .map_err(|_| OperationError::RecoveryRequired)?;
        let grant: [u8; 32] = grant
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)?;
        let protected: Vec<u8> = row
            .try_get(1)
            .map_err(|_| OperationError::RecoveryRequired)?;
        hash_part(&mut hash, part as u8, &grant, &protected);
    }
    Ok((count as u8, hash.finalize().into()))
}

pub(super) struct MovementWitness {
    pub id: [u8; 32],
    pub pool: PoolId,
    pub grant: GrantId,
    pub protected: Vec<u8>,
}
impl MovementWitness {
    pub(super) async fn read(
        connection: &mut SqliteConnection,
        header: &Header,
        id: [u8; 32],
        pool: PoolId,
    ) -> Result<Self, OperationError> {
        let grant = header
            .actor
            .grant_id()
            .ok_or(OperationError::RecoveryRequired)?;
        let protected = sqlx::query_scalar(
            "SELECT protected FROM stock_movements
             WHERE movement_id=? AND actor=? AND grant_id=? AND operation_id=?
             AND pool_id=? AND length(protected) BETWEEN 1 AND 262144",
        )
        .bind(id.as_slice())
        .bind(header.actor.participant().as_bytes().as_slice())
        .bind(grant.as_bytes().as_slice())
        .bind(header.operation.as_bytes().as_slice())
        .bind(pool.as_bytes().as_slice())
        .fetch_optional(connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?
        .ok_or(OperationError::RecoveryRequired)?;
        Ok(Self {
            id,
            pool,
            grant,
            protected,
        })
    }
}

/// A completely decoded original effect. Only the owning family decoder
/// supplies its pool effects and movement witnesses; SQL indexes do not.
pub(super) struct HistoryEntry {
    pub deficit: Option<[u8; 32]>,
    pub delivery: Option<super::delivery::Projection>,
    pub envelope: Option<super::envelope::Projection>,
    pub aborted: Option<super::inventory::abort::Projection>,
    pub preparation: Option<[u8; 32]>,
    pub header: Header,
    pub protected: Vec<u8>,
    pub parts_witness: [u8; 32],
    pub pools: Vec<radroots_domain::stock::PoolSnapshot>,
    pub mapping: Option<radroots_domain::stock::OptionPoolMapping>,
    pub movements: Vec<MovementWitness>,
    pub signing: Option<super::issuance::Projection>,
    pub installation: Option<super::inventory::installation::Projection>,
    /// Derived only by the independently verified obtained-evidence decoder.
    pub local_record: Option<Box<radroots_protocol::commerce::DecodedRecord>>,
}
pub(super) fn history_family(code: i64, catalog: i64) -> Result<Family, OperationError> {
    match code {
        0 => Ok(Family::Inventory),
        1 => Ok(Family::Consent),
        2 if matches!(catalog, 9..=20) => Ok(Family::Acceptance),
        2 => Err(OperationError::UnsupportedOperation),
        3 if matches!(catalog, 10..=20) => Ok(Family::SigningPlan),
        4 if catalog >= 11 => Ok(Family::SigningClaim),
        5 if catalog >= 11 => Ok(Family::SigningEvidence),
        6 if matches!(catalog, 12..=20) => Ok(Family::Installation),
        7 if catalog >= 13 => Ok(Family::AbortedPreparation),
        8 if catalog >= 14 => Ok(Family::OriginalUnissued),
        9 if catalog >= 15 => Ok(Family::ReplayAdmission),
        10 if catalog >= 16 => Ok(Family::Envelope),
        11 if catalog >= 17 => Ok(Family::DeliveryAttempt),
        12 if catalog >= 17 => Ok(Family::DeliveryObservation),
        13 if catalog >= 18 => Ok(Family::RewrapAdmission),
        14 if catalog >= 18 => Ok(Family::RewrappedEnvelope),
        _ => Err(OperationError::RecoveryRequired),
    }
}

pub(super) async fn history(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    let family: Option<i64> =
        sqlx::query_scalar("SELECT family FROM stock_operations WHERE actor=? AND operation_id=?")
            .bind(input.participant().as_bytes().as_slice())
            .bind(operation.as_bytes().as_slice())
            .fetch_optional(&mut *connection)
            .await
            .map_err(|_| OperationError::RecoveryRequired)?;
    let Some(code) = family else {
        return Ok(None);
    };
    let family = history_family(code, authority.catalog)?;
    match family {
        Family::Inventory => {
            Box::pin(history_family_0(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::Consent => {
            Box::pin(history_family_1(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::Acceptance => {
            Box::pin(history_family_2(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::SigningPlan => {
            Box::pin(history_family_3(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::SigningClaim => {
            Box::pin(history_family_4(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::SigningEvidence => {
            Box::pin(history_family_5(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::Installation => {
            Box::pin(history_family_6(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::AbortedPreparation => {
            Box::pin(history_family_7(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::OriginalUnissued => {
            Box::pin(history_family_8(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::ReplayAdmission => {
            Box::pin(history_family_9(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::Envelope | Family::RewrappedEnvelope => {
            Box::pin(history_family_10(
                connection, input, crypto, binding, authority, operation,
            ))
            .await
        }
        Family::DeliveryAttempt | Family::DeliveryObservation => {
            Box::pin(delivery_history(
                connection, input, crypto, binding, authority, operation, family,
            ))
            .await
        }
        Family::RewrapAdmission => Ok(Some(
            Box::pin(super::envelope::admission_history(
                connection, input, crypto, binding, operation,
            ))
            .await?,
        )),
    }
}
// Isolate each authenticated family decoder from the dispatch polling frame.
async fn history_family_0(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    {
        let retained = Box::pin(super::inventory::read_operation(
            connection, input, crypto, binding, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        let (header, parts_witness) = retained.frame.ok_or(OperationError::RecoveryRequired)?;
        let movements = match (retained.movement, retained.movement_protected) {
            (Some(id), Some(protected)) => vec![MovementWitness {
                id,
                pool: retained.receipt.pool().id(),
                grant: retained.original_grant,
                protected,
            }],
            (None, None) => vec![],
            _ => return Err(OperationError::RecoveryRequired),
        };
        Ok(Some(HistoryEntry {
            deficit: retained.deficit_projection,
            delivery: None,
            envelope: None,
            aborted: None,
            preparation: None,
            local_record: None,
            installation: None,
            signing: None,
            header,
            protected: retained.protected,
            parts_witness,
            pools: vec![retained.receipt.pool()],
            mapping: retained.receipt.mapping(),
            movements,
        }))
    }
}
async fn history_family_1(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    {
        let retained = Box::pin(super::consent::read(
            connection,
            input,
            crypto,
            authority.input.grant_id(),
            operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM stock_movements WHERE actor=? AND operation_id=?",
        )
        .bind(input.participant().as_bytes().as_slice())
        .bind(operation.as_bytes().as_slice())
        .fetch_one(connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
        if count != 0 {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(Some(HistoryEntry {
            deficit: None,
            delivery: None,
            envelope: None,
            aborted: None,
            preparation: None,
            local_record: None,
            installation: None,
            signing: None,
            header: retained.frame.header,
            protected: retained.frame.protected,
            parts_witness: retained.frame.parts_witness,
            pools: vec![],
            mapping: None,
            movements: vec![],
        }))
    }
}
async fn history_family_2(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::inventory::acceptance::codec::read(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_3(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    {
        let retained = Box::pin(super::signing_plan::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?;
        Ok(Some(retained.into_history()))
    }
}
async fn history_family_4(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::issuance::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_5(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::issuance::evidence::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_6(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::inventory::installation::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_7(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::inventory::abort::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_8(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::issuance::unissued::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_9(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    _binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::issuance::replay_admission::read_entry(
            connection, input, crypto, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}
async fn history_family_10(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    _authority: &Authority,
    operation: OperationId,
) -> Result<Option<HistoryEntry>, OperationError> {
    Ok(Some(
        Box::pin(super::envelope::read_entry(
            connection, input, crypto, binding, operation,
        ))
        .await?
        .ok_or(OperationError::RecoveryRequired)?
        .into_history(),
    ))
}

// Keep the new large delivery reports outside the legacy history polling frame.
async fn delivery_history(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    binding: &WorkspaceBinding,
    authority: &Authority,
    operation: OperationId,
    family: Family,
) -> Result<Option<HistoryEntry>, OperationError> {
    match family {
        Family::DeliveryAttempt => Ok(Some(
            Box::pin(super::delivery::attempt::read_entry(
                connection,
                input,
                crypto,
                binding,
                authority.input.grant_id(),
                operation,
            ))
            .await?
            .ok_or(OperationError::RecoveryRequired)?
            .into_history(),
        )),
        Family::DeliveryObservation => Ok(Some(
            Box::pin(super::delivery::observation::read_entry(
                connection,
                input,
                crypto,
                binding,
                authority.input.grant_id(),
                operation,
            ))
            .await?
            .ok_or(OperationError::RecoveryRequired)?
            .into_history(),
        )),
        _ => Err(OperationError::RecoveryRequired),
    }
}
pub(super) fn hash_optional(hash: &mut Sha256, value: Option<&[u8]>) -> Result<(), OperationError> {
    hash.update([u8::from(value.is_some())]);
    if let Some(bytes) = value {
        if bytes.len() != 32 {
            return Err(OperationError::RecoveryRequired);
        }
        hash.update(bytes);
    }
    Ok(())
}
impl HistoryEntry {
    pub fn hash(&self, hash: &mut Sha256) -> Result<(), OperationError> {
        let header = &self.header;
        hash.update(header.revision.get().to_be_bytes());
        hash.update(header.actor.participant().as_bytes());
        hash.update(
            header
                .actor
                .grant_id()
                .ok_or(OperationError::RecoveryRequired)?
                .as_bytes(),
        );
        hash.update(header.operation.as_bytes());
        hash.update(header.digest.as_bytes());
        hash.update(header.transaction.as_bytes());
        hash_optional(hash, header.pool.as_ref().map(|v| v.as_bytes().as_slice()))?;
        hash.update(header.head.as_bytes());
        hash.update((self.protected.len() as u64).to_be_bytes());
        hash.update(&self.protected);
        hash.update(header.family.code().to_be_bytes());
        hash_optional(hash, header.order.as_ref().map(|v| v.as_bytes().as_slice()))?;
        hash_optional(
            hash,
            header
                .related_operation
                .as_ref()
                .map(|v| v.as_bytes().as_slice()),
        )?;
        hash_optional(
            hash,
            header
                .subject_grant
                .as_ref()
                .map(|v| v.as_bytes().as_slice()),
        )?;
        hash.update([header.parts]);
        hash.update(self.parts_witness);
        if let Some(deficit) = self.deficit {
            if header.family != Family::Inventory {
                return Err(OperationError::RecoveryRequired);
            }
            hash.update(b"D19");
            hash.update(deficit);
        }
        match (header.family, self.aborted) {
            (Family::AbortedPreparation, Some(projection)) => {
                hash.update(projection.digest(header.actor.participant(), header.operation))
            }
            (Family::AbortedPreparation, None) | (_, Some(_)) => {
                return Err(OperationError::RecoveryRequired);
            }
            (_, None) => {}
        }
        if let Some(preparation) = self.preparation {
            if header.family != Family::Acceptance {
                return Err(OperationError::RecoveryRequired);
            }
            hash.update(b"P13");
            hash.update(preparation);
        }
        match (header.family, self.signing) {
            (
                Family::SigningClaim
                | Family::SigningEvidence
                | Family::OriginalUnissued
                | Family::ReplayAdmission,
                Some(projection),
            ) => hash.update(projection.digest(header.actor.participant(), header.operation)),
            (
                Family::SigningClaim
                | Family::SigningEvidence
                | Family::OriginalUnissued
                | Family::ReplayAdmission,
                None,
            ) => {
                return Err(OperationError::RecoveryRequired);
            }
            (_, Some(_)) => return Err(OperationError::RecoveryRequired),
            (_, None) => {}
        }
        match (header.family, self.installation) {
            (Family::Installation, Some(projection)) => {
                hash.update(projection.digest(header.actor.participant(), header.operation))
            }
            (Family::Installation, None) | (_, Some(_)) => {
                return Err(OperationError::RecoveryRequired);
            }
            (_, None) => {}
        }
        match (header.family, self.envelope) {
            (Family::Envelope, Some(projection @ super::envelope::Projection::Original { .. })) => {
                hash.update(projection.digest(header.actor.participant(), header.operation))
            }
            (
                Family::RewrapAdmission,
                Some(projection @ super::envelope::Projection::Admission { .. }),
            ) => hash.update(projection.digest(header.actor.participant(), header.operation)),
            (
                Family::RewrappedEnvelope,
                Some(projection @ super::envelope::Projection::Rewrap { .. }),
            ) => hash.update(projection.digest(header.actor.participant(), header.operation)),
            (Family::Envelope | Family::RewrapAdmission | Family::RewrappedEnvelope, _)
            | (_, Some(_)) => {
                return Err(OperationError::RecoveryRequired);
            }
            (_, None) => {}
        }
        match (header.family, self.delivery) {
            (
                Family::DeliveryAttempt,
                Some(projection @ super::delivery::Projection::Attempt { .. }),
            )
            | (
                Family::DeliveryObservation,
                Some(projection @ super::delivery::Projection::Observation { .. }),
            ) => {
                hash.update(projection.digest(header.actor.participant(), header.operation));
            }
            (Family::DeliveryAttempt | Family::DeliveryObservation, _) | (_, Some(_)) => {
                return Err(OperationError::RecoveryRequired);
            }
            (_, None) => {}
        }
        if (header.family == Family::SigningEvidence) != self.local_record.is_some() {
            return Err(OperationError::RecoveryRequired);
        }
        if self.movements.len() > 64
            || self
                .movements
                .windows(2)
                .any(|pair| pair[0].id >= pair[1].id)
        {
            return Err(OperationError::RecoveryRequired);
        }
        hash.update([self.movements.len() as u8]);
        for movement in &self.movements {
            hash.update(movement.id);
            hash.update(movement.pool.as_bytes());
            hash.update(movement.grant.as_bytes());
            hash.update((movement.protected.len() as u64).to_be_bytes());
            hash.update(&movement.protected);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
