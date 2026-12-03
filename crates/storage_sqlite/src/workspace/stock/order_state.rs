//! Current order selectors are derived cache data, never business authority.
use super::*;
use radroots_domain::{OperationId, OrderId, PublicKey};
use radroots_storage::command::OperationError;
use sqlx::Row;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Phase {
    Prepared,
    Installed,
    Aborted,
}
impl Phase {
    fn code(self) -> i64 {
        match self {
            Self::Prepared => 0,
            Self::Installed => 1,
            Self::Aborted => 2,
        }
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Marker {
    pub order: OrderId,
    pub actor: PublicKey,
    pub operation: OperationId,
    pub entry: OperationId,
    pub revision: Sequence,
    pub phase: Phase,
}
impl Marker {
    /// Called only with a completely authenticated family-specific entry.
    pub fn from_history(entry: &ledger::HistoryEntry) -> Result<Option<Self>, OperationError> {
        let phase = match entry.header.family {
            ledger::Family::Acceptance => Phase::Prepared,
            ledger::Family::Installation => Phase::Installed,
            ledger::Family::AbortedPreparation => Phase::Aborted,
            _ => return Ok(None),
        };
        Self::from_header(&entry.header, phase).map(Some)
    }
    pub fn from_header(header: &ledger::Header, phase: Phase) -> Result<Self, OperationError> {
        let family = match phase {
            Phase::Prepared => 2,
            Phase::Installed => 6,
            Phase::Aborted => 7,
        };
        if header.family.code() != family {
            return Err(OperationError::RecoveryRequired);
        }
        let operation = match phase {
            Phase::Prepared => header.operation,
            Phase::Installed | Phase::Aborted => header
                .related_operation
                .ok_or(OperationError::RecoveryRequired)?,
        };
        Ok(Self {
            order: header.order.ok_or(OperationError::RecoveryRequired)?,
            actor: header.actor.participant(),
            operation,
            entry: header.operation,
            revision: header.revision,
            phase,
        })
    }
}

pub(super) struct Witness {
    pub order: OrderId,
    pub expected: Option<Marker>,
}
impl Witness {
    /// Compare the complete selected raw cache row after all provider IO.
    pub async fn confirm(&self, connection: &mut SqliteConnection) -> Result<(), OperationError> {
        let row = sqlx::query("SELECT actor,operation_id,entry_id,revision,phase FROM stock_order_states WHERE order_id=?")
            .bind(self.order.as_bytes().as_slice()).fetch_optional(connection).await
            .map_err(|_| OperationError::RecoveryRequired)?;
        let actual = if let Some(row) = row {
            let bytes = |column| {
                row.try_get::<Vec<u8>, _>(column)
                    .map_err(|_| OperationError::RecoveryRequired)?
                    .try_into()
                    .map_err(|_| OperationError::RecoveryRequired)
            };
            let revision: i64 = row
                .try_get(3)
                .map_err(|_| OperationError::RecoveryRequired)?;
            let phase: i64 = row
                .try_get(4)
                .map_err(|_| OperationError::RecoveryRequired)?;
            if revision <= 0 {
                return Err(OperationError::RecoveryRequired);
            }
            Some(Marker {
                order: self.order,
                actor: PublicKey::from_bytes(bytes(0)?)
                    .map_err(|_| OperationError::RecoveryRequired)?,
                operation: OperationId::from_bytes(bytes(1)?),
                entry: OperationId::from_bytes(bytes(2)?),
                revision: Sequence::new(revision as u64)
                    .map_err(|_| OperationError::RecoveryRequired)?,
                phase: match phase {
                    0 => Phase::Prepared,
                    1 => Phase::Installed,
                    2 => Phase::Aborted,
                    _ => return Err(OperationError::RecoveryRequired),
                },
            })
        } else {
            None
        };
        if actual != self.expected {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
    /// The owning BEGIN IMMEDIATE transaction must retain the bound history
    /// and root witnesses as well. This row supplies no independent authority.
    pub async fn advance(
        &self,
        connection: &mut SqliteConnection,
        next: Marker,
    ) -> Result<(), OperationError> {
        if next.order != self.order
            || self
                .expected
                .is_some_and(|old| next.revision <= old.revision)
        {
            return Err(OperationError::RecoveryRequired);
        }
        let catalog: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| OperationError::RecoveryRequired)?;
        let legal = match self.expected {
            None => next.phase == Phase::Prepared,
            Some(old) if old.actor == next.actor => match (old.phase, next.phase) {
                (Phase::Prepared, Phase::Installed | Phase::Aborted) => {
                    old.operation == next.operation
                }
                (Phase::Aborted, Phase::Prepared) => old.operation != next.operation,
                (Phase::Installed, Phase::Prepared) if catalog >= 20 => {
                    old.operation != next.operation
                }
                _ => false,
            },
            Some(_) => false,
        };
        if !legal {
            return Err(OperationError::RecoveryRequired);
        }
        self.confirm(connection).await?;
        let result = if let Some(old) = self.expected {
            sqlx::query("UPDATE stock_order_states SET actor=?,operation_id=?,entry_id=?,revision=?,phase=? WHERE order_id=? AND actor=? AND operation_id=? AND entry_id=? AND revision=? AND phase=?")
                .bind(next.actor.as_bytes().as_slice()).bind(next.operation.as_bytes().as_slice())
                .bind(next.entry.as_bytes().as_slice()).bind(next.revision.get() as i64)
                .bind(next.phase.code()).bind(self.order.as_bytes().as_slice())
                .bind(old.actor.as_bytes().as_slice()).bind(old.operation.as_bytes().as_slice())
                .bind(old.entry.as_bytes().as_slice()).bind(old.revision.get() as i64)
                .bind(old.phase.code()).execute(connection).await
        } else {
            sqlx::query("INSERT INTO stock_order_states(order_id,actor,operation_id,entry_id,revision,phase) VALUES(?,?,?,?,?,?)")
                .bind(next.order.as_bytes().as_slice()).bind(next.actor.as_bytes().as_slice())
                .bind(next.operation.as_bytes().as_slice()).bind(next.entry.as_bytes().as_slice())
                .bind(next.revision.get() as i64).bind(next.phase.code()).execute(connection).await
        }.map_err(|_| OperationError::StorageFailure)?;
        if result.rows_affected() != 1 {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(())
    }
}

/// Constant-memory backward validation of retained decision transitions. Each
/// original preparation remains independently recoverable after a later abort.
pub(super) struct Chain {
    pub latest: Option<Marker>,
    previous: Previous,
    replacements: bool,
}
enum Previous {
    Latest,
    Preparation(OperationId),
    AbortOrGenesis(OperationId),
}
impl Chain {
    pub const fn new(catalog: i64) -> Self {
        Self {
            latest: None,
            previous: Previous::Latest,
            replacements: catalog >= 20,
        }
    }
    pub fn observe(&mut self, marker: Marker) -> Result<(), OperationError> {
        if self.latest.is_none() {
            self.latest = Some(marker);
        }
        match self.previous {
            Previous::Latest => {}
            Previous::Preparation(operation)
                if marker.phase == Phase::Prepared && marker.operation == operation => {}
            Previous::AbortOrGenesis(operation)
                if (marker.phase == Phase::Aborted
                    || (self.replacements && marker.phase == Phase::Installed))
                    && marker.operation != operation => {}
            _ => return Err(OperationError::RecoveryRequired),
        }
        self.previous = match marker.phase {
            Phase::Prepared => Previous::AbortOrGenesis(marker.operation),
            Phase::Installed | Phase::Aborted => Previous::Preparation(marker.operation),
        };
        Ok(())
    }
    pub fn complete(&self) -> Result<(), OperationError> {
        match self.previous {
            Previous::Latest | Previous::AbortOrGenesis(_) => Ok(()),
            Previous::Preparation(_) => Err(OperationError::RecoveryRequired),
        }
    }
}

pub(super) struct Checked {
    pub witness: Witness,
    pub ancestry: inventory::checkpoint::MinimumProof,
}
impl Checked {
    pub async fn confirm(&self, connection: &mut SqliteConnection) -> Result<(), OperationError> {
        Box::pin(self.ancestry.confirm(connection)).await?;
        self.witness.confirm(connection).await
    }
    pub async fn advance(
        &self,
        connection: &mut SqliteConnection,
        next: Marker,
    ) -> Result<(), OperationError> {
        self.confirm(connection).await?;
        self.witness.advance(connection, next).await
    }
}

/// Order history eligibility only. The caller still confirms current consent,
/// exact intent, deadline, provider capability and this proof before dispatch.
pub(super) async fn signing_state(
    turn: &mut inventory::Turn<'_>,
    access: &inventory::Access,
    order: OrderId,
    operation: OperationId,
    allow_installed_copy: bool,
) -> Result<Option<Checked>, OperationError> {
    if access.authority.catalog < 13 {
        return Ok(None);
    }
    let checked = Box::pin(inventory::checkpoint::authenticate_order_state(
        turn.connection,
        turn.selected,
        turn.crypto,
        &access.current,
        &access.authority,
        order,
    ))
    .await?;
    if checked.witness.expected.is_none_or(|value| {
        value.operation != operation
            || !(value.phase == Phase::Prepared
                || (allow_installed_copy && value.phase == Phase::Installed))
    }) {
        return Err(OperationError::StaleState);
    }
    Ok(Some(checked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::fmt;

    // The reducer types carry no production Debug surface; tests format the
    // private markers directly for assertion diagnostics.
    impl fmt::Debug for Phase {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(match self {
                Self::Prepared => "Prepared",
                Self::Installed => "Installed",
                Self::Aborted => "Aborted",
            })
        }
    }

    impl fmt::Debug for Marker {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Marker")
                .field("order", &self.order)
                .field("actor", &self.actor)
                .field("operation", &self.operation)
                .field("entry", &self.entry)
                .field("revision", &self.revision)
                .field("phase", &self.phase)
                .finish()
        }
    }

    /// Builds a synthetic marker for one order and one actor.
    fn marker(phase: Phase, operation: u8, entry: u8, revision: u64) -> Marker {
        Marker {
            order: OrderId::from_bytes([0x6f; 32]),
            actor: PublicKey::from_hex(
                "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
            )
            .unwrap(),
            operation: OperationId::from_bytes([operation; 32]),
            entry: OperationId::from_bytes([entry; 32]),
            revision: Sequence::new(revision).unwrap(),
            phase,
        }
    }

    fn prepared_marker(operation: u8, revision: u64) -> Marker {
        marker(Phase::Prepared, operation, operation, revision)
    }

    #[test]
    fn retained_order_chain_keeps_latest_marker() {
        // Empty history completes at genesis with no retained marker.
        let empty = Chain::new(13);
        empty.complete().unwrap();
        assert_eq!(empty.latest, None);

        // A lone preparation is a complete history.
        let lone = prepared_marker(0xa1, 1);
        let mut chain = Chain::new(13);
        chain.observe(lone).unwrap();
        chain.complete().unwrap();
        assert_eq!(chain.latest, Some(lone));

        // A preparation followed by its own installation.
        let installed = marker(Phase::Installed, 0xa1, 0xb2, 2);
        let prepared = prepared_marker(0xa1, 1);
        let mut chain = Chain::new(13);
        chain.observe(installed).unwrap();
        chain.observe(prepared).unwrap();
        chain.complete().unwrap();
        assert_eq!(chain.latest, Some(installed));

        // A preparation aborted and replaced by a distinct operation.
        let replacement = prepared_marker(0xa2, 3);
        let aborted = marker(Phase::Aborted, 0xa1, 0xb2, 2);
        let prepared = prepared_marker(0xa1, 1);
        let mut chain = Chain::new(13);
        chain.observe(replacement).unwrap();
        chain.observe(aborted).unwrap();
        chain.observe(prepared).unwrap();
        chain.complete().unwrap();
        assert_eq!(chain.latest, Some(replacement));
    }

    #[test]
    fn retained_order_chain_refuses_incomplete_or_crossed_transitions() {
        // A terminal marker without its retained preparation is incomplete.
        let installed = marker(Phase::Installed, 0xa1, 0xb2, 2);
        let mut chain = Chain::new(13);
        chain.observe(installed).unwrap();
        assert_eq!(chain.complete(), Err(OperationError::RecoveryRequired));

        let aborted = marker(Phase::Aborted, 0xa1, 0xb2, 2);
        let mut chain = Chain::new(13);
        chain.observe(aborted).unwrap();
        assert_eq!(chain.complete(), Err(OperationError::RecoveryRequired));

        // An aborted predecessor whose own preparation is missing.
        let mut chain = Chain::new(13);
        chain.observe(prepared_marker(0xa2, 2)).unwrap();
        chain
            .observe(marker(Phase::Aborted, 0xa1, 0xb1, 1))
            .unwrap();
        assert_eq!(chain.complete(), Err(OperationError::RecoveryRequired));

        // An installation cross-linked to another operation's preparation.
        let crossed = prepared_marker(0xa2, 1);
        let mut chain = Chain::new(13);
        chain.observe(installed).unwrap();
        assert_eq!(
            chain.observe(crossed),
            Err(OperationError::RecoveryRequired)
        );

        // While looking for its preparation, reject a terminal marker for the same operation.
        let mut chain = Chain::new(13);
        chain
            .observe(marker(Phase::Installed, 0xa1, 0xb3, 3))
            .unwrap();
        let terminal = marker(Phase::Aborted, 0xa1, 0xb2, 2);
        assert_eq!(
            chain.observe(terminal),
            Err(OperationError::RecoveryRequired)
        );

        // A second preparation with no terminal predecessor between them.
        let successor = prepared_marker(0xa2, 2);
        let mut chain = Chain::new(13);
        chain.observe(successor).unwrap();
        let predecessor = prepared_marker(0xa1, 1);
        assert_eq!(
            chain.observe(predecessor),
            Err(OperationError::RecoveryRequired)
        );

        // The same operation reused after its terminal predecessor.
        let mut chain = Chain::new(13);
        chain.observe(prepared_marker(0xa1, 3)).unwrap();
        let reused = marker(Phase::Aborted, 0xa1, 0xb2, 2);
        assert_eq!(chain.observe(reused), Err(OperationError::RecoveryRequired));
    }

    #[test]
    fn retained_order_chain_admits_installed_predecessor_only_in_catalog20() {
        // The same valid replacement history: prepare, install, then prepare
        // a distinct operation. Only catalog 20 admits the installed
        // predecessor.
        let replacement = prepared_marker(0xa2, 3);
        let installed = marker(Phase::Installed, 0xa1, 0xb2, 2);
        let prepared = prepared_marker(0xa1, 1);
        for catalog in [13, 19] {
            let mut chain = Chain::new(catalog);
            chain.observe(replacement).unwrap();
            assert_eq!(
                chain.observe(installed),
                Err(OperationError::RecoveryRequired)
            );
        }
        let mut chain = Chain::new(20);
        chain.observe(replacement).unwrap();
        chain.observe(installed).unwrap();
        chain.observe(prepared).unwrap();
        chain.complete().unwrap();
        assert_eq!(chain.latest, Some(replacement));

        // An aborted predecessor of a distinct operation stays supported
        // before catalog 20.
        let aborted = marker(Phase::Aborted, 0xa1, 0xb2, 2);
        let mut chain = Chain::new(13);
        chain.observe(replacement).unwrap();
        chain.observe(aborted).unwrap();
        chain.observe(prepared).unwrap();
        chain.complete().unwrap();
        assert_eq!(chain.latest, Some(replacement));
    }
}
