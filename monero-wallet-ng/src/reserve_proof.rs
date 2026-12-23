
use std::collections::HashSet;
use std::io::{self, Read};

use curve25519_dalek::constants::ED25519_BASEPOINT_TABLE;
use curve25519_dalek::{EdwardsPoint, Scalar as DalekScalar};
use monero_address::MoneroAddress;
use monero_interface::{InterfaceError, ProvidesTransactions, TransactionsError};
use monero_oxide_wallet::ed25519::{Commitment, CompressedPoint, Point, Scalar};
use monero_oxide_wallet::extra::Extra;
use monero_oxide_wallet::io::{VarInt, read_bytes};
use monero_oxide_wallet::primitives::keccak256;
use monero_oxide_wallet::ring_signatures::RingSignature;
use monero_oxide_wallet::ringct::EncryptedAmount;
use monero_oxide_wallet::transaction::{Pruned, Transaction};

use crate::rpc::{
    IsKeyImageSpent, KeyImageSpentStatus, MempoolTransactionsError, ProvidesMempoolTransactions,
};

const HEADER: &str = "ReserveProofV2";

const TX_PROOF_DOMAIN_SEPARATOR: &[u8] = b"TXPROOF_V2";

const MAX_OUTPUTS: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reserve {
    pub total: u64,
    pub spent: u64,
}

impl Reserve {
    pub fn unspent(&self) -> u64 {
        self.total - self.spent
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReserveProofError {
    #[error("The reserve proof is invalid: {0}")]
    Invalid(#[from] InvalidReserveProof),
    #[error("Failed to query the Monero node: {0}")]
    Node(#[from] InterfaceError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidReserveProof {
    #[error("it does not start with {HEADER}")]
    Header,
    #[error("it is malformed")]
    Encoding,
    #[error("it lists no outputs")]
    NoOutputs,
    #[error("it lists more than {MAX_OUTPUTS} outputs")]
    TooManyOutputs,
    #[error("it lists more spend keys than its outputs need")]
    TooManySpendKeys,
    #[error("it lists the same output more than once")]
    DuplicateOutput,
    #[error("it does not contain the given address")]
    AddressMissing,
    #[error("the signature of a spend key is invalid")]
    SpendKeySignature,
    #[error("the node does not know a listed transaction")]
    UnknownTransaction,
    #[error("a listed transaction is not confirmed")]
    UnconfirmedTransaction,
    #[error("a listed transaction does not have the listed output")]
    UnknownOutput,
    #[error("the signature of a shared secret is invalid")]
    SharedSecretSignature,
    #[error("the signature of a key image is invalid")]
    KeyImageSignature,
    #[error("the address did not receive a listed output")]
    ForeignOutput,
    #[error("the amount of an output does not match its commitment")]
    Amount,
}

pub async fn check_reserve_proof<P>(
    provider: &P,
    address: &MoneroAddress,
    message: &str,
    proof: &str,
) -> Result<Reserve, ReserveProofError>
where
    P: ProvidesTransactions + ProvidesMempoolTransactions + IsKeyImageSpent,
{
    let proof = ReserveProof::parse(proof)?;
    let prefix_hash = proof.prefix_hash(address, message);
    let spend_keys = proof.verify_spend_keys(address, &prefix_hash)?;

    let tx_ids: Vec<_> = proof.outputs.iter().map(|output| output.tx_id).collect();
    let transactions = provider
        .pruned_transactions(&tx_ids)
        .await
        .map_err(|err| match err {
            TransactionsError::TransactionNotFound => {
                ReserveProofError::Invalid(InvalidReserveProof::UnknownTransaction)
            }
            TransactionsError::InterfaceError(err) => ReserveProofError::Node(err),
            err @ TransactionsError::PrunedTransaction => {
                ReserveProofError::Node(InterfaceError::InterfaceError(err.to_string()))
            }
        })?;

    let mempool: HashSet<_> = provider
        .mempool_transaction_hashes()
        .await
        .map_err(|MempoolTransactionsError::Interface(err)| err)?
        .into_iter()
        .collect();
    if tx_ids.iter().any(|tx_id| mempool.contains(tx_id)) {
        return Err(InvalidReserveProof::UnconfirmedTransaction.into());
    }

    let key_images: Vec<_> = proof
        .outputs
        .iter()
        .map(|output| output.key_image.to_bytes())
        .collect();
    let spent_statuses = provider.is_key_image_spent(&key_images).await?;

    let mut reserve = Reserve { total: 0, spent: 0 };
    for ((output, transaction), spent_status) in
        proof.outputs.iter().zip(&transactions).zip(spent_statuses)
    {
        let amount = output.verify(transaction, address, &prefix_hash, &spend_keys)?;

        reserve.total = reserve
            .total
            .checked_add(amount)
            .ok_or(InvalidReserveProof::Amount)?;
        if spent_status != KeyImageSpentStatus::Unspent {
            reserve.spent += amount;
        }
    }

    Ok(reserve)
}

struct ReserveProof {
    outputs: Vec<ProvenOutput>,
    spend_keys: Vec<(CompressedPoint, Signature)>,
}

struct ProvenOutput {
    tx_id: [u8; 32],
    index_in_tx: u64,
    shared_secret: CompressedPoint,
    key_image: CompressedPoint,
    shared_secret_signature: Signature,
    key_image_signature: RingSignature,
}

struct Signature {
    c: Scalar,
    r: Scalar,
}

impl ReserveProof {
    fn parse(proof: &str) -> Result<Self, InvalidReserveProof> {
        let encoded = proof
            .strip_prefix(HEADER)
            .ok_or(InvalidReserveProof::Header)?;
        let bytes = monero_base58::decode(encoded).ok_or(InvalidReserveProof::Encoding)?;

        let mut reader = bytes.as_slice();
        let proof = Self::read(&mut reader).map_err(|_| InvalidReserveProof::Encoding)?;
        if !reader.is_empty() {
            return Err(InvalidReserveProof::Encoding);
        }

        if proof.outputs.is_empty() {
            return Err(InvalidReserveProof::NoOutputs);
        }
        if proof.outputs.len() > MAX_OUTPUTS {
            return Err(InvalidReserveProof::TooManyOutputs);
        }
        if proof.spend_keys.len() > proof.outputs.len() + 1 {
            return Err(InvalidReserveProof::TooManySpendKeys);
        }

        let mut key_images = HashSet::new();
        if !proof
            .outputs
            .iter()
            .all(|output| key_images.insert(output.key_image))
        {
            return Err(InvalidReserveProof::DuplicateOutput);
        }

        Ok(proof)
    }

    fn read(reader: &mut impl Read) -> io::Result<Self> {
        Ok(Self {
            outputs: read_container(reader, ProvenOutput::read)?,
            spend_keys: read_container(reader, |reader| {
                read_expected_varint(reader, 2)?;
                Ok((CompressedPoint::read(reader)?, Signature::read(reader)?))
            })?,
        })
    }

    fn prefix_hash(&self, address: &MoneroAddress, message: &str) -> [u8; 32] {
        let mut data = message.as_bytes().to_vec();
        data.extend(address.spend().compress().to_bytes());
        data.extend(address.view().compress().to_bytes());
        for output in &self.outputs {
            data.extend(output.key_image.to_bytes());
        }

        keccak256(data)
    }

    fn verify_spend_keys(
        &self,
        address: &MoneroAddress,
        prefix_hash: &[u8; 32],
    ) -> Result<HashSet<CompressedPoint>, InvalidReserveProof> {
        let all_valid = self
            .spend_keys
            .iter()
            .all(|(key, signature)| signature.verify(prefix_hash, key));
        if !all_valid {
            return Err(InvalidReserveProof::SpendKeySignature);
        }

        let spend_keys: HashSet<_> = self.spend_keys.iter().map(|(key, _)| *key).collect();
        if !spend_keys.contains(&address.spend().compress()) {
            return Err(InvalidReserveProof::AddressMissing);
        }

        Ok(spend_keys)
    }
}

impl ProvenOutput {
    fn read(reader: &mut impl Read) -> io::Result<Self> {
        read_expected_varint(reader, 0)?;

        Ok(Self {
            tx_id: read_bytes(reader)?,
            index_in_tx: VarInt::read(reader)?,
            shared_secret: CompressedPoint::read(reader)?,
            key_image: CompressedPoint::read(reader)?,
            shared_secret_signature: Signature::read(reader)?,
            key_image_signature: RingSignature::read(1, reader)?,
        })
    }

    fn verify(
        &self,
        transaction: &Transaction<Pruned>,
        address: &MoneroAddress,
        prefix_hash: &[u8; 32],
        spend_keys: &HashSet<CompressedPoint>,
    ) -> Result<u64, InvalidReserveProof> {
        let index =
            usize::try_from(self.index_in_tx).map_err(|_| InvalidReserveProof::UnknownOutput)?;
        let output = transaction
            .prefix()
            .outputs
            .get(index)
            .ok_or(InvalidReserveProof::UnknownOutput)?;
        let output_key = output
            .key
            .decompress()
            .ok_or(InvalidReserveProof::UnknownOutput)?;

        let shared_secret = self
            .shared_secret
            .decompress()
            .ok_or(InvalidReserveProof::SharedSecretSignature)?;
        let is_shared_secret_valid =
            tx_public_keys(transaction, index)
                .into_iter()
                .any(|tx_public_key| {
                    self.shared_secret_signature.verify_shared_secret(
                        prefix_hash,
                        tx_public_key,
                        address.view(),
                        shared_secret,
                    )
                });
        if !is_shared_secret_valid {
            return Err(InvalidReserveProof::SharedSecretSignature);
        }

        if !self
            .key_image_signature
            .verify(prefix_hash, &[output.key], &self.key_image)
        {
            return Err(InvalidReserveProof::KeyImageSignature);
        }

        let shared_key = shared_key(shared_secret, index);
        let spend_key = output_key.into() - &shared_key.into() * ED25519_BASEPOINT_TABLE;
        if !spend_keys.contains(&Point::from(spend_key).compress()) {
            return Err(InvalidReserveProof::ForeignOutput);
        }

        if let Some(amount) = output.amount {
            return Ok(amount);
        }

        let Transaction::V2 {
            proofs: Some(proofs),
            ..
        } = transaction
        else {
            return Err(InvalidReserveProof::Amount);
        };
        let encrypted_amount = proofs
            .base
            .encrypted_amounts
            .get(index)
            .ok_or(InvalidReserveProof::Amount)?;
        let commitment = decrypt_amount(encrypted_amount, shared_key);
        if proofs.base.commitments.get(index) != Some(&commitment.commit().compress()) {
            return Err(InvalidReserveProof::Amount);
        }

        Ok(commitment.amount)
    }
}

impl Signature {
    fn read(reader: &mut impl Read) -> io::Result<Self> {
        Ok(Self {
            c: Scalar::read(reader)?,
            r: Scalar::read(reader)?,
        })
    }

    fn verify(&self, prefix_hash: &[u8; 32], public_key: &CompressedPoint) -> bool {
        let Some(point) = public_key.decompress() else {
            return false;
        };
        if self.c == Scalar::ZERO {
            return false;
        }

        let commitment = self.commitment_to_base(point);
        if commitment == CompressedPoint::IDENTITY {
            return false;
        }

        let challenge =
            Scalar::hash([*prefix_hash, public_key.to_bytes(), commitment.to_bytes()].concat());
        challenge == self.c
    }

    fn verify_shared_secret(
        &self,
        prefix_hash: &[u8; 32],
        tx_public_key: Point,
        view_key: Point,
        shared_secret: Point,
    ) -> bool {
        let x = self.commitment_to_base(view_key);
        let c: DalekScalar = self.c.into();
        let r: DalekScalar = self.r.into();
        let y: EdwardsPoint = c * shared_secret.into() + r * tx_public_key.into();

        let challenge = Scalar::hash(
            [
                *prefix_hash,
                shared_secret.compress().to_bytes(),
                x.to_bytes(),
                Point::from(y).compress().to_bytes(),
                keccak256(TX_PROOF_DOMAIN_SEPARATOR),
                view_key.compress().to_bytes(),
                tx_public_key.compress().to_bytes(),
                [0; 32],
            ]
            .concat(),
        );
        challenge == self.c
    }

    fn commitment_to_base(&self, public_key: Point) -> CompressedPoint {
        Point::from(EdwardsPoint::vartime_double_scalar_mul_basepoint(
            &self.c.into(),
            &public_key.into(),
            &self.r.into(),
        ))
        .compress()
    }
}

fn tx_public_keys(transaction: &Transaction<Pruned>, index: usize) -> Vec<Point> {
    let Some((mut keys, additional)) = Extra::read(&mut transaction.prefix().extra.as_slice())
        .ok()
        .and_then(|extra| extra.keys())
    else {
        return Vec::new();
    };

    keys.extend(additional.and_then(|additional| additional.get(index).copied()));
    keys
}

fn shared_key(shared_secret: Point, index: usize) -> Scalar {
    let derivation = Point::from(shared_secret.into().mul_by_cofactor());
    let mut data = derivation.compress().to_bytes().to_vec();
    VarInt::write(&index, &mut data).expect("writing to a Vec to succeed");

    Scalar::hash(data)
}

fn decrypt_amount(encrypted: &EncryptedAmount, shared_key: Scalar) -> Commitment {
    let shared_key = <[u8; 32]>::from(shared_key);

    match encrypted {
        EncryptedAmount::Original { mask, amount } => {
            let mask_key = Scalar::hash(shared_key);
            let amount_key = Scalar::hash(<[u8; 32]>::from(mask_key));

            let mask = DalekScalar::from_bytes_mod_order(*mask) - mask_key.into();
            let amount = DalekScalar::from_bytes_mod_order(*amount) - amount_key.into();

            Commitment::new(Scalar::from(mask), first_u64(&amount.to_bytes()))
        }
        EncryptedAmount::Compact { amount } => {
            let mask = Scalar::hash([b"commitment_mask".as_slice(), &shared_key].concat());
            let amount_key = keccak256([b"amount".as_slice(), &shared_key].concat());

            Commitment::new(mask, u64::from_le_bytes(*amount) ^ first_u64(&amount_key))
        }
    }
}

fn first_u64(bytes: &[u8; 32]) -> u64 {
    let (first, _) = bytes
        .split_first_chunk()
        .expect("32 bytes to have a first chunk of 8 bytes");
    u64::from_le_bytes(*first)
}

fn read_container<R: Read, T>(
    reader: &mut R,
    mut read_element: impl FnMut(&mut R) -> io::Result<T>,
) -> io::Result<Vec<T>> {
    let length: u64 = VarInt::read(reader)?;

    let mut elements = Vec::new();
    for _ in 0..length {
        elements.push(read_element(reader)?);
    }
    Ok(elements)
}

fn read_expected_varint(reader: &mut impl Read, expected: u64) -> io::Result<()> {
    let value: u64 = VarInt::read(reader)?;
    if value != expected {
        return Err(io::Error::other(format!(
            "Expected {expected} but got {value}"
        )));
    }
    Ok(())
}
