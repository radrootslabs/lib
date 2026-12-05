//! Catalog19 owner-private losses against retained, installed original allocations.
//! The SQL index is only a projection. Full protected ancestry authenticates its
//! complete contents and is reread under the same final transaction fence.
use super::allocations::InstalledAllocation;
use super::*;
use radroots_domain::{
    AgreementLineId, PublicKey,
    stock::{ObligationBacking, StockTicks},
};

pub(super) const MAX_LOSSES: usize = 32;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Loss {
    pub(super) acceptance: OperationId,
    pub(super) installation: OperationId,
    pub(super) line: AgreementLineId,
    pub(super) before: ObligationBacking,
    pub(super) after: ObligationBacking,
}
impl Loss {
    pub(super) fn quantity(&self) -> Result<StockTicks, OperationError> {
        let quantity = self
            .before
            .backed()
            .checked_sub(self.after.backed())
            .map_err(|_| OperationError::RecoveryRequired)?;
        if quantity == StockTicks::ZERO
            || self.before.lose_backing(quantity).ok() != Some(self.after)
        {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(quantity)
    }
    pub(super) fn metadata(&self, pool: PoolId) -> radroots_storage::inventory::StockDeficit {
        radroots_storage::inventory::StockDeficit::from_host_metadata(
            self.acceptance,
            self.installation,
            self.line,
            pool,
            self.after,
        )
    }
}

/// Available stock is corrected first. Any remainder selects still-backed
/// installed allocations by original installation revision then original line
/// order. Preparatory and quarantined claims are never silently depleted.
pub(super) async fn plan(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    command: &radroots_storage::inventory::CapturedInventoryCommand,
    before: Option<PoolSnapshot>,
    before_revision: u64,
) -> Result<Vec<Loss>, OperationError> {
    use radroots_domain::stock::AvailableStockCorrection;
    let radroots_storage::inventory::CapturedInventoryCommand::CorrectPool(command) = command
    else {
        return Ok(Vec::new());
    };
    if command.input().kind() == AvailableStockCorrection::Add {
        return Ok(Vec::new());
    }
    let pool = before.ok_or(OperationError::StaleState)?;
    if pool.id() != command.input().pool_id()
        || pool.version() != command.input().expected_version()
    {
        return Err(OperationError::StaleState);
    }
    let quantity = pool
        .unit()
        .ticks_for(
            radroots_domain::Quantity::new(command.input().amount().amount(), pool.unit().unit())
                .map_err(|_| OperationError::InvalidCommand)?,
        )
        .map_err(|_| OperationError::InvalidCommand)?;
    let physical = pool.balances().physical();
    if quantity <= physical.available {
        return Ok(Vec::new());
    }
    let mut remaining = quantity
        .checked_sub(physical.available)
        .map_err(|_| OperationError::InvalidCommand)?;
    if remaining > physical.committed_hold {
        return Err(OperationError::StaleState);
    }
    let mut cursor = super::allocations::InstalledCursor::new(pool.id(), before_revision)?;
    let mut losses = Vec::new();
    while remaining != StockTicks::ZERO {
        let allocation = Box::pin(cursor.next(connection, input, crypto))
            .await?
            .ok_or(OperationError::RecoveryRequired)?;
        let before = allocation
            .backing(connection, input, crypto, before_revision)
            .await?;
        let backed = before.backed();
        if backed == StockTicks::ZERO {
            continue;
        }
        if losses.len() == MAX_LOSSES {
            return Err(WorkspaceError::Capacity.into());
        }
        let quantity = remaining.min(backed);
        let after = before
            .lose_backing(quantity)
            .map_err(|_| OperationError::RecoveryRequired)?;
        losses.push(Loss {
            acceptance: allocation.acceptance,
            installation: allocation.installation,
            line: allocation.allocation.line_id(),
            before,
            after,
        });
        remaining = remaining
            .checked_sub(quantity)
            .map_err(|_| OperationError::RecoveryRequired)?;
    }
    Ok(losses)
}

pub(super) fn quantity(losses: &[Loss]) -> Result<StockTicks, OperationError> {
    if losses.len() > MAX_LOSSES {
        return Err(WorkspaceError::Capacity.into());
    }
    let mut quantity = StockTicks::ZERO;
    for (index, loss) in losses.iter().enumerate() {
        if losses[..index]
            .iter()
            .any(|prior| prior.acceptance == loss.acceptance && prior.line == loss.line)
        {
            return Err(OperationError::RecoveryRequired);
        }
        quantity = quantity
            .checked_add(loss.quantity()?)
            .map_err(|_| OperationError::RecoveryRequired)?;
    }
    Ok(quantity)
}

/// Index rows contain only identities. Actual prior quantities remain inside
/// bounded protected operation bodies; no plaintext numeric sum is authoritative.
pub(super) async fn prior_quantity(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    original: &InstalledAllocation,
    before_revision: u64,
) -> Result<StockTicks, OperationError> {
    let mut quantity = StockTicks::ZERO;
    let mut cursor = 0_u64;
    loop {
        let row = sqlx::query("SELECT o.revision,CASE WHEN length(o.operation_id)=32 THEN o.operation_id END FROM stock_deficits d JOIN stock_operations o ON o.actor=d.actor AND o.operation_id=d.operation_id WHERE d.actor=? AND d.acceptance_id=? AND d.installation_id=? AND d.line_id=? AND d.pool_id=? AND o.revision>? AND o.revision<? ORDER BY o.revision LIMIT 1")
            .bind(input.participant().as_bytes().as_slice()).bind(original.acceptance.as_bytes().as_slice())
            .bind(original.installation.as_bytes().as_slice()).bind(original.allocation.line_id().as_bytes().as_slice())
            .bind(original.allocation.pool_id().as_bytes().as_slice()).bind(cursor as i64).bind(before_revision as i64)
            .fetch_optional(&mut *connection).await.map_err(|_| OperationError::RecoveryRequired)?;
        let Some(row) = row else {
            return Ok(quantity);
        };
        let revision: i64 = row
            .try_get(0)
            .map_err(|_| OperationError::RecoveryRequired)?;
        let operation: Vec<u8> = row
            .try_get::<Option<Vec<u8>>, _>(1)
            .map_err(|_| OperationError::RecoveryRequired)?
            .ok_or(OperationError::RecoveryRequired)?;
        if revision <= 0 {
            return Err(OperationError::RecoveryRequired);
        }
        cursor = revision as u64;
        let operation = OperationId::from_bytes(
            operation
                .try_into()
                .map_err(|_| OperationError::RecoveryRequired)?,
        );
        let frame = super::super::ledger::read(connection, input, crypto, operation)
            .await?
            .ok_or(OperationError::RecoveryRequired)?;
        let loss = retained_loss(&frame, original, 19)?;
        if frame.header.revision.get() != cursor {
            return Err(OperationError::RecoveryRequired);
        }
        quantity = quantity
            .checked_add(loss.quantity()?)
            .map_err(|_| OperationError::RecoveryRequired)?;
    }
}

/// Decode the same loss body for both retained catalog 19 and current replay.
/// The caller has already authenticated the selected ledger and row revision.
pub(super) fn retained_loss(
    frame: &super::super::ledger::Retained,
    original: &InstalledAllocation,
    catalog: i64,
) -> Result<Loss, OperationError> {
    let (request, data) = super::codec::decode_operation(&frame.body, catalog)?;
    let header = &frame.header;
    if header.family != super::super::ledger::Family::Inventory
        || request.command().context().operation_id() != header.operation
        || request.command().digest() != header.digest
        || data.revision != header.revision
        || data.head != header.head
        || data.pool.id() != original.allocation.pool_id()
    {
        return Err(OperationError::RecoveryRequired);
    }
    select_loss(data.losses, original)
}

fn select_loss(losses: Vec<Loss>, original: &InstalledAllocation) -> Result<Loss, OperationError> {
    let mut matching = losses.into_iter().filter(|loss| {
        loss.acceptance == original.acceptance
            && loss.installation == original.installation
            && loss.line == original.allocation.line_id()
    });
    let loss = matching.next().ok_or(OperationError::RecoveryRequired)?;
    if matching.next().is_some() {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(loss)
}

fn projection_hash() -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.deficit_projection.v1\0");
    hash
}
pub(super) fn digest(pool: PoolId, losses: &[Loss]) -> Result<[u8; 32], OperationError> {
    let mut ordered: Vec<_> = losses.iter().collect();
    ordered.sort_by_key(|loss| (loss.acceptance, loss.line));
    let mut hash = projection_hash();
    hash.update((ordered.len() as u64).to_be_bytes());
    for loss in ordered {
        hash.update(loss.acceptance.as_bytes());
        hash.update(loss.installation.as_bytes());
        hash.update(loss.line.as_bytes());
        hash.update(pool.as_bytes());
    }
    Ok(hash.finalize().into())
}
pub(in crate::workspace::stock) async fn raw_projection(
    connection: &mut SqliteConnection,
    actor: &[u8; 32],
    operation: &[u8; 32],
) -> Result<[u8; 32], OperationError> {
    let rows = sqlx::query("SELECT CASE WHEN length(acceptance_id)=32 THEN acceptance_id END,CASE WHEN length(installation_id)=32 THEN installation_id END,CASE WHEN length(line_id)=32 THEN line_id END,CASE WHEN length(pool_id)=32 THEN pool_id END FROM stock_deficits WHERE actor=? AND operation_id=? ORDER BY acceptance_id,line_id LIMIT 33")
        .bind(actor.as_slice()).bind(operation.as_slice()).fetch_all(connection).await
        .map_err(|_| OperationError::RecoveryRequired)?;
    if rows.len() > MAX_LOSSES {
        return Err(OperationError::RecoveryRequired);
    }
    let mut hash = projection_hash();
    hash.update((rows.len() as u64).to_be_bytes());
    for row in rows {
        for column in 0..4 {
            let value: Vec<u8> = row
                .try_get::<Option<Vec<u8>>, _>(column)
                .map_err(|_| OperationError::RecoveryRequired)?
                .ok_or(OperationError::RecoveryRequired)?;
            hash.update(value);
        }
    }
    Ok(hash.finalize().into())
}
pub(super) async fn insert(
    connection: &mut SqliteConnection,
    actor: PublicKey,
    operation: OperationId,
    pool: PoolId,
    losses: &[Loss],
) -> Result<(), OperationError> {
    for loss in losses {
        sqlx::query("INSERT INTO stock_deficits(actor,operation_id,acceptance_id,installation_id,line_id,pool_id) VALUES(?,?,?,?,?,?)")
            .bind(actor.as_bytes().as_slice()).bind(operation.as_bytes().as_slice())
            .bind(loss.acceptance.as_bytes().as_slice()).bind(loss.installation.as_bytes().as_slice())
            .bind(loss.line.as_bytes().as_slice()).bind(pool.as_bytes().as_slice())
            .execute(&mut *connection).await.map_err(|_| OperationError::StorageFailure)?;
    }
    if raw_projection(connection, actor.as_bytes(), operation.as_bytes()).await?
        != digest(pool, losses)?
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_deficit_lineage(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    acceptance_operation: OperationId,
    loss_operation: OperationId,
) {
    use super::super::ledger::{self, Family, Header};
    use radroots_domain::stock::StockAllocation;

    let prepared = super::acceptance::codec::read(connection, input, crypto, acceptance_operation)
        .await
        .unwrap()
        .unwrap();
    let allocations = prepared.original_allocations().unwrap();
    assert_eq!(allocations.len(), 1);
    let installation: Vec<u8> = sqlx::query_scalar(
        "SELECT entry_id FROM stock_agreements WHERE actor=? AND operation_id=?",
    )
    .bind(input.participant().as_bytes().as_slice())
    .bind(acceptance_operation.as_bytes().as_slice())
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    let original = InstalledAllocation {
        acceptance: acceptance_operation,
        installation: OperationId::from_bytes(installation.try_into().unwrap()),
        allocation: allocations[0],
    };
    let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *connection)
        .await
        .unwrap();
    let frame = ledger::read(connection, input, crypto, loss_operation)
        .await
        .unwrap()
        .unwrap();
    let loss = retained_loss(&frame, &original, catalog).unwrap();
    assert_eq!(loss.quantity().unwrap().get(), 2);
    assert_eq!(loss.after.remaining().get(), 3);
    assert_eq!(loss.after.deficit().get(), 2);

    type Change = fn(&mut Header);
    let changes: [(&str, Change); 5] = [
        ("family", |header| header.family = Family::SigningPlan),
        ("operation", |header| {
            header.operation = OperationId::from_bytes([0xbd; 32])
        }),
        ("digest", |header| {
            header.digest = CommandDigest::from_bytes([0xbd; 32])
        }),
        ("revision", |header| {
            header.revision = Sequence::new(header.revision.get() + 1).unwrap()
        }),
        ("head", |header| {
            header.head = CheckpointDigest::from_bytes([0xbd; 32])
        }),
    ];
    for (field, change) in changes {
        let mut crossed = ledger::read(connection, input, crypto, loss_operation)
            .await
            .unwrap()
            .unwrap();
        change(&mut crossed.header);
        assert!(
            matches!(
                retained_loss(&crossed, &original, catalog),
                Err(OperationError::RecoveryRequired)
            ),
            "{field}"
        );
    }
    let other_pool = InstalledAllocation {
        acceptance: original.acceptance,
        installation: original.installation,
        allocation: StockAllocation::new(
            original.allocation.line_id(),
            PoolId::from_bytes([0xbd; 32]),
            original.allocation.ticks(),
        )
        .unwrap(),
    };
    assert!(matches!(
        retained_loss(&frame, &other_pool, catalog),
        Err(OperationError::RecoveryRequired)
    ));
    let restored = ledger::read(connection, input, crypto, loss_operation)
        .await
        .unwrap()
        .unwrap();
    assert!(restored.body == frame.body);
    assert!(retained_loss(&restored, &original, catalog).unwrap() == loss);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loss(id: u8, backed: StockTicks, quantity: StockTicks) -> Loss {
        let before = ObligationBacking::new(backed, backed, StockTicks::ZERO).unwrap();
        Loss {
            acceptance: OperationId::from_bytes([id; 32]),
            installation: OperationId::from_bytes([40; 32]),
            line: AgreementLineId::from_bytes([41; 32]),
            before,
            after: before.lose_backing(quantity).unwrap(),
        }
    }

    #[test]
    fn retained_loss_preserves_the_obligation_and_consumes_backing() {
        let one = StockTicks::new(1).unwrap();
        let two = StockTicks::new(2).unwrap();
        let original = loss(1, two, one);
        assert_eq!(original.quantity().unwrap(), one);
        assert_eq!(original.after.remaining(), two);
        assert_eq!(original.after.deficit(), one);

        for after in [
            original.before,
            ObligationBacking::new(
                StockTicks::new(3).unwrap(),
                StockTicks::new(3).unwrap(),
                StockTicks::ZERO,
            )
            .unwrap(),
            ObligationBacking::new(one, one, StockTicks::ZERO).unwrap(),
        ] {
            let invalid = Loss {
                after,
                ..original.clone()
            };
            assert!(matches!(
                invalid.quantity(),
                Err(OperationError::RecoveryRequired)
            ));
        }
    }

    #[test]
    fn retained_loss_selection_requires_one_exact_original_allocation() {
        use radroots_domain::stock::StockAllocation;

        let one = StockTicks::new(1).unwrap();
        let matching = loss(1, one, one);
        let original = InstalledAllocation {
            acceptance: matching.acceptance,
            installation: matching.installation,
            allocation: StockAllocation::new(matching.line, PoolId::from_bytes([43; 32]), one)
                .unwrap(),
        };
        let crossed = vec![
            loss(2, one, one),
            Loss {
                installation: OperationId::from_bytes([44; 32]),
                ..matching.clone()
            },
            Loss {
                line: AgreementLineId::from_bytes([45; 32]),
                ..matching.clone()
            },
        ];
        assert!(matches!(
            select_loss(crossed.clone(), &original),
            Err(OperationError::RecoveryRequired)
        ));
        let mut mixed = crossed;
        mixed.push(matching.clone());
        assert!(select_loss(mixed, &original).unwrap() == matching);
        assert!(matches!(
            select_loss(vec![matching.clone(), matching], &original),
            Err(OperationError::RecoveryRequired)
        ));
    }

    #[test]
    fn retained_loss_quantity_refuses_duplicate_allocations_and_excess_totals() {
        let one = StockTicks::new(1).unwrap();
        let first = loss(1, one, one);
        let mut separate_line = first.clone();
        separate_line.line = AgreementLineId::from_bytes([42; 32]);
        assert_eq!(quantity(&[]).unwrap(), StockTicks::ZERO);
        assert_eq!(
            quantity(&[first.clone(), separate_line]).unwrap(),
            StockTicks::new(2).unwrap()
        );
        let mut same_allocation = first.clone();
        same_allocation.installation = OperationId::from_bytes([42; 32]);
        assert!(matches!(
            quantity(&[first.clone(), same_allocation]),
            Err(OperationError::RecoveryRequired)
        ));
        let full = loss(2, StockTicks::MAX, StockTicks::MAX);
        assert!(matches!(
            quantity(&[full, first]),
            Err(OperationError::RecoveryRequired)
        ));
        let mut batch: Vec<_> = (1..=32).map(|id| loss(id, one, one)).collect();
        assert_eq!(quantity(&batch).unwrap(), StockTicks::new(32).unwrap());
        batch.push(loss(33, one, one));
        assert!(matches!(
            quantity(&batch),
            Err(OperationError::Workspace(WorkspaceError::Capacity))
        ));
    }

    #[tokio::test]
    async fn retained_deficit_projection_verifies_the_exact_loss_limit_in_sqlite() {
        let actor = crate::workspace::tests::participant();
        let operation = OperationId::from_bytes([42; 32]);
        let pool = PoolId::from_bytes([43; 32]);
        let one = StockTicks::new(1).unwrap();
        let ordered: Vec<_> = (1..=32).map(|id| loss(id, one, one)).collect();
        let reversed: Vec<_> = ordered.iter().rev().cloned().collect();
        let expected = digest(pool, &ordered).unwrap();
        for catalog in [19, 20] {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(":memory:")
                .foreign_keys(false);
            let mut db = SqliteConnection::connect_with(&options).await.unwrap();
            for (_, _, _, sql) in schema::objects(catalog).unwrap() {
                sqlx::raw_sql(sql).execute(&mut db).await.unwrap();
            }
            insert(&mut db, actor, operation, pool, &reversed)
                .await
                .unwrap();
            assert_eq!(
                raw_projection(&mut db, actor.as_bytes(), operation.as_bytes())
                    .await
                    .unwrap(),
                expected
            );

            let mut transaction = db.begin().await.unwrap();
            assert_eq!(
                insert(
                    &mut transaction,
                    actor,
                    operation,
                    pool,
                    &[loss(33, one, one)]
                )
                .await,
                Err(OperationError::RecoveryRequired)
            );
            transaction.rollback().await.unwrap();
            assert_eq!(
                raw_projection(&mut db, actor.as_bytes(), operation.as_bytes())
                    .await
                    .unwrap(),
                expected
            );
            db.close().await.unwrap();
        }
    }
}
