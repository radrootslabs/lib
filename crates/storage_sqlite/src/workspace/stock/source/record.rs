use super::*;
use sqlx::{Row, sqlite::SqliteRow};
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Header {
    pub version: u8,
    #[serde(deserialize_with = "super::super::object")]
    pub manifest: Manifest,
    pub transaction: TransactionId,
    pub revision: Sequence,
    #[serde(deserialize_with = "super::super::required_nullable")]
    pub previous: Option<CheckpointDigest>,
    pub head: CheckpointDigest,
    pub grant: GrantId,
    pub principal: String,
    pub authorization: StockAuthorizationRef,
}
pub(super) struct RetainedHeader {
    pub header: Header,
    pub protected: Vec<u8>,
}
pub(super) fn encode(value: &impl Serialize) -> Result<Zeroizing<Vec<u8>>, OperationError> {
    let bytes =
        Zeroizing::new(serde_json::to_vec(value).map_err(|_| OperationError::StorageFailure)?);
    if bytes.len() > 16 * 1024 {
        return Err(OperationError::InvalidCommand);
    }
    Ok(bytes)
}
pub(super) fn head(
    input: &AttachmentInput,
    value: &Header,
) -> Result<CheckpointDigest, OperationError> {
    #[derive(Serialize)]
    struct Fields<'a> {
        version: u8,
        manifest: &'a Manifest,
        transaction: TransactionId,
        revision: Sequence,
        previous: Option<CheckpointDigest>,
        grant: GrantId,
        principal: &'a str,
        authorization: StockAuthorizationRef,
    }
    let fields = Fields {
        version: value.version,
        manifest: &value.manifest,
        transaction: value.transaction,
        revision: value.revision,
        previous: value.previous,
        grant: value.grant,
        principal: &value.principal,
        authorization: value.authorization,
    };
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.source_chain.v1\0");
    hash.update(input.workspace_id().as_bytes());
    hash.update(input.authority().executor_id().as_bytes());
    hash.update(input.authority().generation().get().to_be_bytes());
    hash.update(input.route_digest().as_bytes());
    hash.update(encode(&fields)?.as_slice());
    Ok(CheckpointDigest::from_bytes(hash.finalize().into()))
}
impl Header {
    pub fn validate(&self, input: &AttachmentInput) -> Result<(), OperationError> {
        let known = self.manifest.profile == StockSourceProfile::Known;
        if self.version != 1
            || self.revision.get() == 0
            || (self.revision.get() == 1) != self.previous.is_none()
            || self.principal.is_empty()
            || self.principal.len() > 128
            || self.principal.chars().any(char::is_control)
            || known != self.manifest.record.is_some()
            || known != self.manifest.canonical_digest.is_some()
            || self.head != head(input, self)?
        {
            return Err(OperationError::RecoveryRequired);
        }
        for piece in self.manifest.pieces {
            if piece.bytes == 0
                || piece.bytes > 64 * 1024
                || u32::from(piece.parts) != piece.bytes.div_ceil(16 * 1024)
            {
                return Err(OperationError::RecoveryRequired);
            }
        }
        Ok(())
    }
    pub fn receipt(&self, input: &AttachmentInput) -> Result<StockSourceReceipt, OperationError> {
        Ok(StockSourceReceipt {
            transaction: self.transaction,
            envelope: self.manifest.envelope,
            record: self.manifest.record,
            profile: self.manifest.profile,
            checkpoint: StockSourceCheckpointRef::from_host_metadata(
                input.authority(),
                self.revision,
                Some(self.head),
            )?
            .with_authorization(self.authorization),
        })
    }
}
pub(super) async fn read(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    envelope: EnvelopeEventId,
) -> Result<Option<RetainedHeader>, OperationError> {
    let row=sqlx::query("SELECT record_id,transaction_id,revision,chain_head,CASE WHEN length(protected) BETWEEN 1 AND 262144 THEN protected END FROM stock_source_evidence WHERE envelope_id=?").bind(envelope.as_bytes().as_slice()).fetch_optional(connection).await.map_err(|_|OperationError::RecoveryRequired)?;
    let Some(row) = row else { return Ok(None) };
    authenticate_evidence(row, input, crypto, envelope)
        .await
        .map(Some)
}

pub(super) async fn read_revision(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    revision: u64,
) -> Result<RetainedHeader, OperationError> {
    let indexed_revision = i64::try_from(revision).map_err(|_| OperationError::RecoveryRequired)?;
    let row = sqlx::query(
        "SELECT record_id,transaction_id,revision,chain_head,
                CASE WHEN length(protected) BETWEEN 1 AND 262144 THEN protected END,
                envelope_id
         FROM stock_source_evidence WHERE revision=? AND length(envelope_id)=32",
    )
    .bind(indexed_revision)
    .fetch_optional(connection)
    .await
    .map_err(|_| OperationError::RecoveryRequired)?
    .ok_or(OperationError::RecoveryRequired)?;
    let envelope: Vec<u8> = row
        .try_get(5)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let envelope = EnvelopeEventId::from_bytes(
        envelope
            .try_into()
            .map_err(|_| OperationError::RecoveryRequired)?,
    );
    let retained = authenticate_evidence(row, input, crypto, envelope).await?;
    if retained.header.revision.get() != revision {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(retained)
}

async fn authenticate_evidence(
    row: SqliteRow,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    envelope: EnvelopeEventId,
) -> Result<RetainedHeader, OperationError> {
    let protected: Vec<u8> = row
        .try_get::<Option<Vec<u8>>, _>(4)
        .map_err(|_| OperationError::RecoveryRequired)?
        .ok_or(OperationError::RecoveryRequired)?;
    let clear = crypto
        .open_stock_record(input, "source_evidence", envelope.as_bytes(), &protected)
        .await?;
    let header: Header = clear
        .expose_secret(|bytes| super::super::closed_record(bytes))
        .map_err(|_| OperationError::RecoveryRequired)?;
    header.validate(input)?;
    let logical: Option<Vec<u8>> = row
        .try_get(0)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let tx: Vec<u8> = row
        .try_get(1)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let revision: i64 = row
        .try_get(2)
        .map_err(|_| OperationError::RecoveryRequired)?;
    let head: Vec<u8> = row
        .try_get(3)
        .map_err(|_| OperationError::RecoveryRequired)?;
    if header.manifest.envelope != envelope
        || logical != header.manifest.record.map(|id| id.as_bytes().to_vec())
        || tx != header.transaction.as_bytes()
        || revision <= 0
        || revision as u64 != header.revision.get()
        || head != header.head.as_bytes()
    {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(RetainedHeader { header, protected })
}

#[cfg(test)]
pub(in crate::workspace::stock) async fn verify_retained_metadata(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    record: RecordId,
) {
    use sqlx::Connection;

    let known = read_revision(connection, input, crypto, 2).await.unwrap();
    let unsupported = read_revision(connection, input, crypto, 3).await.unwrap();
    assert_eq!(known.header.manifest.profile, StockSourceProfile::Known);
    assert_eq!(known.header.manifest.record, Some(record));
    assert!(known.header.manifest.canonical_digest.is_some());
    assert!(known.header.previous.is_some());
    assert_eq!(
        unsupported.header.manifest.profile,
        StockSourceProfile::Unsupported
    );
    assert!(unsupported.header.manifest.record.is_none());
    assert!(unsupported.header.manifest.canonical_digest.is_none());

    type ChangeHeader = fn(&mut Header);
    let rejected: &[(&str, ChangeHeader)] = &[
        ("unknown version", |header| header.version = 0),
        ("zero revision", |header| {
            header.revision = Sequence::new(0).unwrap()
        }),
        ("missing predecessor", |header| header.previous = None),
        ("missing principal", |header| header.principal.clear()),
        ("principal is too long", |header| {
            header.principal.push_str(&"p".repeat(129))
        }),
        ("principal includes a control character", |header| {
            header.principal.push('\n')
        }),
        ("known source has no record", |header| {
            header.manifest.record = None
        }),
        ("known source has no canonical digest", |header| {
            header.manifest.canonical_digest = None
        }),
        ("empty original part", |header| {
            header.manifest.pieces[0].bytes = 0
        }),
        ("oversized original part", |header| {
            header.manifest.pieces[1].bytes = 64 * 1024 + 1
        }),
        ("inconsistent part count", |header| {
            header.manifest.pieces[2].parts = 0
        }),
    ];
    for (field, change) in rejected {
        let mut changed = known.header.clone();
        change(&mut changed);
        changed.head = head(input, &changed).unwrap();
        assert_eq!(
            changed.validate(input),
            Err(OperationError::RecoveryRequired),
            "{field}"
        );
    }
    let mut wrong_head = known.header.clone();
    let mut digest = *wrong_head.head.as_bytes();
    digest[0] ^= 1;
    wrong_head.head = CheckpointDigest::from_bytes(digest);
    assert_eq!(
        wrong_head.validate(input),
        Err(OperationError::RecoveryRequired)
    );

    for (record, canonical_digest) in [
        (known.header.manifest.record, None),
        (None, known.header.manifest.canonical_digest),
    ] {
        let mut changed = unsupported.header.clone();
        changed.manifest.record = record;
        changed.manifest.canonical_digest = canonical_digest;
        changed.head = head(input, &changed).unwrap();
        assert_eq!(
            changed.validate(input),
            Err(OperationError::RecoveryRequired)
        );
    }

    let envelope = known.header.manifest.envelope;
    for change in [
        "UPDATE stock_source_evidence SET record_id=NULL WHERE envelope_id=?",
        "UPDATE stock_source_evidence SET transaction_id=zeroblob(32) WHERE envelope_id=?",
        "UPDATE stock_source_evidence SET revision=revision+10 WHERE envelope_id=?",
        "UPDATE stock_source_evidence SET chain_head=zeroblob(32) WHERE envelope_id=?",
    ] {
        let mut tx = connection.begin().await.unwrap();
        assert_eq!(
            sqlx::query(change)
                .bind(envelope.as_bytes().as_slice())
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(
            matches!(
                read(&mut tx, input, crypto, envelope).await,
                Err(OperationError::RecoveryRequired)
            ),
            "{change}"
        );
        tx.rollback().await.unwrap();
    }
    let restored = read(connection, input, crypto, envelope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored.header.receipt(input).unwrap(),
        known.header.receipt(input).unwrap()
    );
    assert!(restored.protected == known.protected);
    unsupported.header.validate(input).unwrap();
}

pub(super) fn part_id(envelope: EnvelopeEventId, role: u8, part: u8) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.source_part_key.v1\0");
    hash.update(envelope.as_bytes());
    hash.update([role, part]);
    hash.finalize().into()
}
pub(super) async fn canonical(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    id: RecordId,
) -> Result<Option<(Zeroizing<Vec<u8>>, Vec<u8>)>, OperationError> {
    let row: Option<Option<Vec<u8>>> = sqlx::query_scalar("SELECT CASE WHEN length(protected) BETWEEN 1 AND 262144 THEN protected END FROM stock_source_records WHERE record_id=?")
        .bind(id.as_bytes().as_slice())
        .fetch_optional(connection)
        .await
        .map_err(|_| OperationError::RecoveryRequired)?;
    let Some(protected) = row else {
        return Ok(None);
    };
    let protected = protected.ok_or(OperationError::RecoveryRequired)?;
    let clear = crypto
        .open_stock_record(input, "source_record", id.as_bytes(), &protected)
        .await?;
    let canonical = clear.expose_secret(|bytes| {
        let decoded = radroots_protocol::commerce::decode(bytes)
            .map_err(|_| OperationError::RecoveryRequired)?;
        if decoded.record_id() != id {
            return Err(OperationError::RecoveryRequired);
        }
        let encoded = radroots_protocol::commerce::EncodedRecord::capture(decoded.content())
            .map_err(|_| OperationError::RecoveryRequired)?;
        if encoded.protected_wire() != bytes {
            return Err(OperationError::RecoveryRequired);
        }
        Ok(Zeroizing::new(bytes.to_vec()))
    })?;
    Ok(Some((canonical, protected)))
}
pub(super) async fn read_part(
    connection: &mut SqliteConnection,
    envelope: EnvelopeEventId,
    role: u8,
    part: u8,
) -> Result<Option<Vec<u8>>, OperationError> {
    sqlx::query_scalar::<_, Option<Vec<u8>>>(
        "SELECT CASE WHEN length(protected) BETWEEN 1 AND 262144 THEN protected END
         FROM stock_source_parts WHERE envelope_id=? AND role=? AND part=?",
    )
    .bind(envelope.as_bytes().as_slice())
    .bind(i64::from(role))
    .bind(i64::from(part))
    .fetch_optional(connection)
    .await
    .map_err(|_| OperationError::RecoveryRequired)?
    .map(|value| value.ok_or(OperationError::RecoveryRequired))
    .transpose()
}

fn parts_hash() -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"radroots.seller_stock.source_parts_snapshot.v1\0");
    hash
}

async fn require_part_count(
    connection: &mut SqliteConnection,
    envelope: EnvelopeEventId,
    expected: i64,
) -> Result<(), OperationError> {
    let actual: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stock_source_parts WHERE envelope_id=?")
            .bind(envelope.as_bytes().as_slice())
            .fetch_one(connection)
            .await
            .map_err(|_| OperationError::RecoveryRequired)?;
    if actual != expected {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

pub(super) async fn pieces(
    connection: &mut SqliteConnection,
    input: &AttachmentInput,
    crypto: &WorkspaceCrypto,
    header: &Header,
) -> Result<([Zeroizing<Vec<u8>>; 3], [u8; 32]), OperationError> {
    let mut pieces: [Zeroizing<Vec<u8>>; 3] = std::array::from_fn(|_| Zeroizing::new(Vec::new()));
    let envelope = header.manifest.envelope;
    let mut witness = parts_hash();
    let mut count = 0;
    for (role, piece) in header.manifest.pieces.iter().enumerate() {
        for part in 0..piece.parts {
            let protected = read_part(connection, envelope, role as u8, part)
                .await?
                .ok_or(OperationError::RecoveryRequired)?;
            hash_part(&mut witness, role as u8, part, &protected);
            let clear = crypto
                .open_stock_record(
                    input,
                    "source_part",
                    &part_id(envelope, role as u8, part),
                    &protected,
                )
                .await?;
            clear.expose_secret(|bytes| {
                let expected = if part + 1 == piece.parts {
                    piece.bytes as usize - (usize::from(piece.parts) - 1) * 16 * 1024
                } else {
                    16 * 1024
                };
                if bytes.len() != expected {
                    return Err(OperationError::RecoveryRequired);
                }
                pieces[role].extend_from_slice(bytes);
                Ok(())
            })?;
            count += 1;
        }
        let actual: [u8; 32] = Sha256::digest(pieces[role].as_slice()).into();
        if pieces[role].len() != piece.bytes as usize || actual != piece.digest {
            return Err(OperationError::RecoveryRequired);
        }
    }
    require_part_count(connection, envelope, count).await?;
    Ok((pieces, witness.finalize().into()))
}
fn hash_part(hash: &mut Sha256, role: u8, part: u8, protected: &[u8]) {
    hash.update([role, part]);
    hash.update((protected.len() as u64).to_be_bytes());
    hash.update(protected);
}
pub(super) async fn confirm_parts(
    connection: &mut SqliteConnection,
    header: &Header,
    expected: [u8; 32],
) -> Result<(), OperationError> {
    let envelope = header.manifest.envelope;
    let mut hash = parts_hash();
    let mut count = 0;
    for (role, piece) in header.manifest.pieces.iter().enumerate() {
        for part in 0..piece.parts {
            let protected = read_part(connection, envelope, role as u8, part)
                .await?
                .ok_or(OperationError::RecoveryRequired)?;
            hash_part(&mut hash, role as u8, part, &protected);
            count += 1;
        }
    }
    require_part_count(connection, envelope, count).await?;
    let digest: [u8; 32] = hash.finalize().into();
    if digest != expected {
        return Err(OperationError::RecoveryRequired);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::tests::participant;
    use radroots_domain::UnixSeconds;

    fn retained_header() -> (AttachmentInput, Header) {
        let (input, _, _) = SellerStockConfig::new(
            participant(),
            participant(),
            "source owner",
            UnixSeconds::new(200).unwrap(),
        )
        .unwrap()
        .enroll(
            UnixSeconds::new(100).unwrap(),
            WorkspaceId::from_bytes([15; 32]),
            ExecutorId::from_bytes([16; 32]),
            GrantId::from_bytes([17; 32]),
            AttachmentProof::from_protected_input(&[18; 32]).unwrap(),
        )
        .unwrap();
        let mut header = Header {
            version: 1,
            manifest: Manifest {
                envelope: EnvelopeEventId::from_bytes([19; 32]),
                seal: EnvelopeEventId::from_bytes([20; 32]),
                rumor: RumorEventId::from_bytes([21; 32]),
                profile: StockSourceProfile::Known,
                record: Some(RecordId::from_bytes([22; 32])),
                canonical_digest: Some([23; 32]),
                pieces: [
                    Piece {
                        bytes: 64 * 1024,
                        digest: [24; 32],
                        parts: 4,
                    },
                    Piece {
                        bytes: 16 * 1024,
                        digest: [25; 32],
                        parts: 1,
                    },
                    Piece {
                        bytes: 1,
                        digest: [26; 32],
                        parts: 1,
                    },
                ],
            },
            transaction: TransactionId::from_bytes([27; 32]),
            revision: Sequence::new(1).unwrap(),
            previous: None,
            head: CheckpointDigest::from_bytes([0; 32]),
            grant: input.grant_id(),
            principal: "source owner".into(),
            authorization: StockAuthorizationRef::from_host_metadata(
                Sequence::new(1).unwrap(),
                CheckpointDigest::from_bytes([28; 32]),
            )
            .unwrap(),
        };
        header.head = head(&input, &header).unwrap();
        (input, header)
    }

    #[tokio::test]
    async fn private_source_parts_keep_the_exact_three_roles_and_complete_witness() {
        let (input, mut header) = retained_header();
        let fixture = crate::workspace::tests::CryptoFixture::new();
        let crypto = fixture.crypto();
        let envelope = header.manifest.envelope;
        let originals = [
            (0..4)
                .flat_map(|part| vec![part; 16 * 1024])
                .collect::<Vec<_>>(),
            vec![5; 16 * 1024],
            vec![6],
        ];
        for (original, piece) in originals.iter().zip(&mut header.manifest.pieces) {
            assert_eq!(original.len(), piece.bytes as usize);
            piece.digest = Sha256::digest(original).into();
        }
        header.head = head(&input, &header).unwrap();
        header.validate(&input).unwrap();

        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        for (_, _, _, sql) in crate::workspace::stock::schema::objects(20).unwrap() {
            sqlx::raw_sql(sql).execute(&mut db).await.unwrap();
        }
        sqlx::query("INSERT INTO stock_source_evidence(envelope_id,transaction_id,revision,chain_head,protected) VALUES(?,?,1,?,?)")
            .bind(envelope.as_bytes().as_slice())
            .bind(header.transaction.as_bytes().as_slice())
            .bind(header.head.as_bytes().as_slice())
            .bind([1_u8].as_slice())
            .execute(&mut db)
            .await
            .unwrap();

        for (role, original) in originals.iter().enumerate() {
            for (part, bytes) in original.chunks(16 * 1024).enumerate() {
                let protected = crypto
                    .seal_stock_record(
                        &input,
                        "source_part",
                        &part_id(envelope, role as u8, part as u8),
                        bytes,
                    )
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO stock_source_parts(envelope_id,role,part,protected) VALUES(?,?,?,?)")
                    .bind(envelope.as_bytes().as_slice())
                    .bind(role as i64)
                    .bind(part as i64)
                    .bind(protected)
                    .execute(&mut db)
                    .await
                    .unwrap();
            }
        }
        let (decoded, witness) = pieces(&mut db, &input, &crypto, &header).await.unwrap();
        for (actual, expected) in decoded.iter().zip(&originals) {
            assert_eq!(actual.as_slice(), expected);
        }
        confirm_parts(&mut db, &header, witness).await.unwrap();
        assert!(read_part(&mut db, envelope, 2, 1).await.unwrap().is_none());

        let shortened = crypto
            .seal_stock_record(
                &input,
                "source_part",
                &part_id(envelope, 0, 1),
                &originals[0][..16 * 1024 - 1],
            )
            .await
            .unwrap();
        let mut tx = db.begin().await.unwrap();
        let changed =
            sqlx::query("UPDATE stock_source_parts SET protected=? WHERE role=0 AND part=1")
                .bind(shortened)
                .execute(&mut *tx)
                .await
                .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert!(matches!(
            pieces(&mut tx, &input, &crypto, &header).await,
            Err(OperationError::RecoveryRequired)
        ));
        assert_eq!(
            confirm_parts(&mut tx, &header, witness).await,
            Err(OperationError::RecoveryRequired)
        );
        tx.rollback().await.unwrap();

        let mut tx = db.begin().await.unwrap();
        let added = sqlx::query(
            "INSERT INTO stock_source_parts(envelope_id,role,part,protected)
                                  SELECT envelope_id,role,1,protected FROM stock_source_parts
                                  WHERE role=2 AND part=0",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(added.rows_affected(), 1);
        assert!(matches!(
            pieces(&mut tx, &input, &crypto, &header).await,
            Err(OperationError::RecoveryRequired)
        ));
        assert_eq!(
            confirm_parts(&mut tx, &header, witness).await,
            Err(OperationError::RecoveryRequired)
        );
        tx.rollback().await.unwrap();

        sqlx::query("PRAGMA ignore_check_constraints=ON")
            .execute(&mut db)
            .await
            .unwrap();
        let mut tx = db.begin().await.unwrap();
        let changed = sqlx::query(
            "UPDATE stock_source_parts SET protected=zeroblob(0) WHERE role=2 AND part=0",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert_eq!(
            read_part(&mut tx, envelope, 2, 0).await,
            Err(OperationError::RecoveryRequired)
        );
        tx.rollback().await.unwrap();

        confirm_parts(&mut db, &header, witness).await.unwrap();
        let (restored, restored_witness) = pieces(&mut db, &input, &crypto, &header).await.unwrap();
        assert_eq!(restored_witness, witness);
        for (actual, expected) in restored.iter().zip(&originals) {
            assert_eq!(actual.as_slice(), expected);
        }
        db.close().await.unwrap();
    }

    #[test]
    fn source_header_preserves_the_canonical_profile_and_part_bounds() {
        let (input, header) = retained_header();
        let wire = encode(&header).unwrap();
        let decoded: Header = crate::workspace::stock::closed_record(&wire).unwrap();
        decoded.validate(&input).unwrap();
        let receipt = decoded.receipt(&input).unwrap();
        assert_eq!(receipt.transaction_id(), header.transaction);
        assert_eq!(receipt.profile(), StockSourceProfile::Known);
        assert_eq!(receipt.checkpoint().head(), Some(header.head));

        type HeaderChange = fn(&mut Header);
        let changes: &[(&str, HeaderChange)] = &[
            ("version", |header| header.version = 2),
            ("zero revision", |header| {
                header.revision = Sequence::new(0).unwrap()
            }),
            ("missing predecessor", |header| {
                header.revision = Sequence::new(2).unwrap()
            }),
            ("empty observer", |header| header.principal.clear()),
            ("oversized observer", |header| {
                header.principal = "p".repeat(129)
            }),
            ("control character in observer", |header| {
                header.principal.push('\n')
            }),
            ("missing canonical record", |header| {
                header.manifest.record = None
            }),
            ("missing canonical digest", |header| {
                header.manifest.canonical_digest = None
            }),
            ("empty piece", |header| header.manifest.pieces[0].bytes = 0),
            ("piece above limit", |header| {
                header.manifest.pieces[0].bytes += 1
            }),
            ("wrong part count", |header| {
                header.manifest.pieces[0].parts = 3
            }),
        ];
        for (field, change) in changes {
            let mut invalid = header.clone();
            change(&mut invalid);
            invalid.head = head(&input, &invalid).unwrap();
            assert!(
                matches!(
                    invalid.validate(&input),
                    Err(OperationError::RecoveryRequired)
                ),
                "{field}"
            );
        }

        let mut wrong_head = header.clone();
        wrong_head.head = CheckpointDigest::from_bytes([29; 32]);
        assert!(matches!(
            wrong_head.validate(&input),
            Err(OperationError::RecoveryRequired)
        ));
        let mut unsupported = header;
        unsupported.manifest.profile = StockSourceProfile::Unsupported;
        unsupported.manifest.record = None;
        unsupported.manifest.canonical_digest = None;
        unsupported.head = head(&input, &unsupported).unwrap();
        unsupported.validate(&input).unwrap();
        assert_eq!(
            unsupported.receipt(&input).unwrap().profile(),
            StockSourceProfile::Unsupported
        );
    }
}
