#![allow(non_snake_case)]

use crate::common::{CROSS_CURVE_PROOF_SYSTEM, Message0, Message1, Message2, Message3, Message4};
use anyhow::{Context, Result, anyhow, bail};
use bitcoin_wallet::primitives::Subscription;
use ecdsa_fun::Signature;
use ecdsa_fun::adaptor::{Adaptor, HashTranscript};
use ecdsa_fun::nonce::Deterministic;
use monero::BlockHeight;
use rand::{CryptoRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use sigma_fun::ext::dl_secp256k1_ed25519_eq::CrossCurveDLEQProof;
use std::fmt;
use std::sync::Arc;
use swap_core::bitcoin::{
    self, CancelTimelock, ExpiredTimelocks, PunishTimelock, RemainingRefundTimelock, Transaction,
    TxCancel, TxFullRefund, TxLock, TxMercy, TxPartialRefund, TxReclaim, TxWithhold, Txid,
    current_epoch,
};
use swap_core::compat::{IntoDalekNg, IntoMoneroOxide};
use swap_core::monero;
use swap_core::monero::{ScalarExt, TransferProofMaybeWithTxKey};
use swap_serde::bitcoin::address_serde;
use uuid::Uuid;

mod apollo;
mod secret_keys;

pub use secret_keys::SwapSecretKeys;

pub use apollo::State3Apollo;
#[cfg(any(test, feature = "test-support"))]
pub use apollo::test_support as apollo_test_support;

/// Hermes funding below this is considered insufficient to pay the Hermes
/// transaction's fee, and no Hermes transaction is published.
pub const HERMES_FUNDING_LOWER_BOUND_PICONERO: u64 = 50_000_000;

/// Progress of the on-chain Hermes channel: construct, publish, then confirm
/// the transaction.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub enum HermesProgress {
    /// Haven't determined yet if Hermes can be used.
    None,
    /// Building the transaction.
    Constructing,
    /// Signed, not yet published.
    Constructed(
        #[serde(with = "swap_serde::monero::transaction")]
        monero_oxide_wallet::transaction::Transaction,
    ),
    /// Broadcast, not yet confirmed.
    Published(
        #[serde(with = "swap_serde::monero::transaction")]
        monero_oxide_wallet::transaction::Transaction,
    ),
    /// Confirmed on-chain.
    Confirmed(
        #[serde(with = "swap_serde::monero::transaction")]
        monero_oxide_wallet::transaction::Transaction,
    ),
}

impl HermesProgress {
    /// The constructed Hermes transaction, once it exists.
    pub fn tx(&self) -> Option<&monero_oxide_wallet::transaction::Transaction> {
        match self {
            HermesProgress::None | HermesProgress::Constructing => None,
            HermesProgress::Constructed(tx)
            | HermesProgress::Published(tx)
            | HermesProgress::Confirmed(tx) => Some(tx),
        }
    }
}

impl fmt::Display for HermesProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HermesProgress::None => "none",
            HermesProgress::Constructing => "constructing",
            HermesProgress::Constructed(_) => "constructed",
            HermesProgress::Published(_) => "published",
            HermesProgress::Confirmed(_) => "confirmed",
        })
    }
}

/// Progress of the Apollo transaction.
/// Each change appends a progress row to a separate table. The latest row is the current progress.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub enum ApolloProgress {
    Constructed(Transaction),
    Published(Transaction),
    Confirmed(Transaction),
    /// The publisher cannot send the Apollo transaction any more.
    /// A conflicting transaction replaced the lock transaction, or the transactions do not fit together.
    Abandoned(Transaction),
}

impl ApolloProgress {
    pub fn tx(&self) -> &Transaction {
        match self {
            Self::Constructed(tx)
            | Self::Published(tx)
            | Self::Confirmed(tx)
            | Self::Abandoned(tx) => tx,
        }
    }

    /// Returns true if the publisher has no more work for the Apollo transaction.
    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Confirmed(_) | Self::Abandoned(_))
    }
}

/// The price of the quote the taker accepted and how far the offered Monero amount may be below the amount that price implies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct AcceptedQuoteTerms {
    /// Price of one XMR in the accepted quote.
    pub quoted_price: bitcoin::Amount,
    /// How many percent below the Monero amount implied by `quoted_price` the offer may be.
    pub max_offer_difference_to_quote_percent: u32,
    /// The anti-spam deposit ratio of the refund policy in the accepted quote.
    /// Zero means a full refund.
    pub anti_spam_deposit_ratio: rust_decimal::Decimal,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub enum BobState {
    Started {
        btc_amount: bitcoin::Amount,
        tx_lock_fee: bitcoin::Amount,
        /// The Apollo transaction fee, estimated once when the swap starts. It becomes the value of the Apollo output.
        /// `None` means the swap has no Apollo.
        #[serde(default)]
        tx_apollo_fee: Option<bitcoin::Amount>,
        #[serde(with = "address_serde")]
        change_address: bitcoin::Address,
        /// `None` for swaps that were started before the accepted quote was recorded.
        #[serde(default)]
        accepted_quote_terms: Option<AcceptedQuoteTerms>,
    },
    SwapSetupCompleted(State2),
    BtcLockReadyToPublish {
        btc_lock_tx_signed: Transaction,
        /// The signed Apollo transaction. Bob saves it as the first progress row right before the
        /// lock transaction is broadcast. `None` means the swap has no Apollo.
        #[serde(default)]
        apollo_tx: Option<Transaction>,
        state3: State3,
        monero_wallet_restore_blockheight: BlockHeight,
        /// Alice gives up on the swap if the lock transaction does not reach the
        /// mempool in time, so we must not broadcast it after this (UTC Unix
        /// seconds). `None` for swaps saved before the deadline existed.
        #[serde(default)]
        publish_deadline: Option<i64>,
        /// Saved before the first broadcast. Until then the signed lock
        /// transaction never left our database, so the swap can still be aborted.
        #[serde(default)]
        broadcast_attempted: bool,
    },
    BtcLocked {
        state3: State3,
        monero_wallet_restore_blockheight: BlockHeight,
    },
    /// Bob has found a candidate for the Monero lock transaction.
    /// This could either be that Alice sent us the transfer proof or that we have observed an incoming transfer
    /// into the view-only wallet that matches the expected amount.
    ///
    /// Bob has not yet verified that the transaction sends the correct amount of Monero to the wallet.
    /// Bob has not yet ensured that the transaction is fully confirmed.
    XmrLockTransactionCandidate {
        state: State3,
        lock_transfer_proof: TransferProofMaybeWithTxKey,
        monero_wallet_restore_blockheight: BlockHeight,
    },
    /// Bob has seen a Monero transaction for which he has verified that it transfers the correct amount of Monero to the wallet.
    ///
    /// Bob has not yet verified that the transaction is fully confirmed.
    XmrLockTransactionSeen {
        state: State3,
        lock_transfer_proof: TransferProofMaybeWithTxKey,
        monero_wallet_restore_blockheight: BlockHeight,
        /// What Alice attached to the lock transaction to fund the Hermes
        /// transaction. None if she attached no Hermes output.
        #[serde(default)]
        hermes_amount: Option<monero::Amount>,
    },
    /// Bob has verified that the correct amount of Monero has been locked and fully confirmed.
    /// It is safe to transmit the encrypted signature to Alice.
    XmrLocked(State4),
    /// The encrypted signature is ready; we deliver it over two orthogonal
    /// channels concurrently: the on-chain Hermes channel (`hermes`) and the
    /// p2p channel (`p2p_sent`). We leave for `EncSigSent` once both complete.
    EncSigReadyToBeSent {
        state: State4,
        /// Progress of the on-chain Hermes channel.
        hermes: HermesProgress,
        /// Whether we have already sent it over p2p.
        #[serde(default)]
        p2p_sent: bool,
    },
    EncSigSent {
        state: State4,
        #[serde(default, with = "swap_serde::monero::transaction::option")]
        hermes_tx: Option<monero_oxide_wallet::transaction::Transaction>,
    },
    BtcRedeemed(State5),
    WaitingForCancelTimelockExpiration {
        state: State3,
        monero_wallet_restore_blockheight: BlockHeight,
    },
    CancelTimelockExpired(State6),
    BtcCancelPublished(State6),
    BtcCancelled(State6),
    BtcRefundPublished(State6),
    BtcEarlyRefundPublished(State6),
    BtcPartialRefundPublished(State6),
    BtcRefunded(State6),
    BtcEarlyRefunded(State6),
    BtcPartiallyRefunded(State6),
    /// Waiting for RemainingRefundTimelock to expire after partial refund confirmed.
    /// During this time, Alice may publish TxWithhold.
    WaitingForReclaimTimelockExpiration(State6),
    /// RemainingRefundTimelock has expired, we can now publish TxReclaim.
    ReclaimTimelockExpired(State6),
    /// Alice published TxWithhold before we could publish TxReclaim.
    BtcWithholdPublished(State6),
    /// TxWithhold has been confirmed. The amnesty output is now burnt.
    BtcWithheld(State6),
    BtcReclaimPublished(State6),
    BtcReclaimConfirmed(State6),
    /// Alice published TxMercy (using our presigned signature) to refund us.
    BtcMercyPublished(State6),
    /// TxMercy has been confirmed. We received the burnt funds back.
    BtcMercyConfirmed(State6),
    /// We have constructed and signed the Monero redeem transaction but have
    /// not yet published it.
    XmrRedeemConstructed {
        state: State5,
        /// The signed transaction blob to publish, serialized as wire-format hex.
        #[serde(with = "swap_serde::monero::transaction")]
        xmr_redeem_tx: monero_oxide_wallet::transaction::Transaction,
    },
    /// We have published the Monero redeem transaction but it has not yet been
    /// included in a block.
    XmrRedeemPublished {
        state: State5,
        /// The signed transaction blob we published, serialized as wire-format hex.
        #[serde(with = "swap_serde::monero::transaction")]
        xmr_redeem_tx: monero_oxide_wallet::transaction::Transaction,
    },
    XmrRedeemed {
        tx_lock_id: bitcoin::Txid,
    },
    /// If we do not refund within `PUNISH_TIMELOCK` blocks of either us or alice publishing
    /// [TxCancel], then alice may punish us by forcibly redeeming the BTC.
    BtcPunished {
        state: State6,
        // TODO: This attribute is redundant and unused
        tx_lock_id: bitcoin::Txid,
    },
    SafelyAborted,
}

/// An enum abstracting over the different combination of
/// refund signatures Alice could have sent us.
/// Maintains backward compatibility with old swaps (which only had the full refund signature).
///
/// # IMPORTANT
/// This enum must be `#[untagged]` and maintain the field names in order to be backwards compatible
/// with the database.
/// Changing any of that is a breaking change.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum RefundSignatures {
    /// Alice has only signed the partial refund transaction (most cases).
    /// Includes the amnesty signature which is always provided in new swaps.
    Partial {
        tx_partial_refund_encsig: bitcoin::EncryptedSignature,
        tx_reclaim_sig: bitcoin::Signature,
    },
    /// Alice has signed both the partial and full refund transactions.
    /// Includes the amnesty signature which is always provided in new swaps.
    Full {
        tx_partial_refund_encsig: bitcoin::EncryptedSignature,
        // Serde rename keeps + untagged + flatten keeps this backwards compatible with old swaps in the database.
        #[serde(rename = "tx_refund_encsig")]
        tx_full_refund_encsig: bitcoin::EncryptedSignature,
        tx_reclaim_sig: bitcoin::Signature,
    },
    /// Alice has only signed the full refund transaction.
    /// This is only used to maintain backwards compatibility for older swaps
    /// from before the partial refund protocol change.
    /// See [#675](https://github.com/eigenwallet/core/pull/675).
    Legacy {
        // Serde rename keeps + untagged + flatten keeps this backwards compatible with old swaps in the database.
        #[serde(rename = "tx_refund_encsig")]
        tx_full_refund_encsig: bitcoin::EncryptedSignature,
    },
}

/// Either a full refund or a partial refund
pub enum RefundType {
    Full,
    Partial {
        total_swap_amount: bitcoin::Amount,
        btc_amnesty_amount: bitcoin::Amount,
    },
}

impl fmt::Display for BobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BobState::Started { .. } => write!(f, "quote has been requested"),
            BobState::SwapSetupCompleted(..) => write!(f, "execution setup done"),
            BobState::BtcLockReadyToPublish { .. } => {
                write!(f, "btc lock ready to publish")
            }
            BobState::BtcLocked { .. } => write!(f, "btc is locked"),
            BobState::XmrLockTransactionCandidate { .. } => {
                write!(f, "xmr lock transaction candidate found")
            }
            BobState::XmrLockTransactionSeen { .. } => write!(f, "xmr lock transaction seen"),
            BobState::XmrLocked(..) => write!(f, "xmr is locked"),
            BobState::EncSigReadyToBeSent { .. } => {
                write!(f, "encrypted signature ready to be sent")
            }
            BobState::EncSigSent { .. } => write!(f, "encrypted signature is sent"),
            BobState::BtcRedeemed(..) => write!(f, "btc is redeemed"),
            BobState::WaitingForCancelTimelockExpiration { .. } => {
                write!(f, "waiting for cancel timelock expiration")
            }
            BobState::CancelTimelockExpired(..) => write!(f, "cancel timelock is expired"),
            BobState::BtcCancelPublished(..) => write!(f, "btc cancel is published"),
            BobState::BtcCancelled(..) => write!(f, "btc is cancelled"),
            BobState::BtcRefundPublished { .. } => write!(f, "btc refund is published"),
            BobState::BtcEarlyRefundPublished { .. } => write!(f, "btc early refund is published"),
            BobState::BtcPartialRefundPublished { .. } => {
                write!(f, "btc partial refund is published")
            }
            BobState::BtcRefunded(..) => write!(f, "btc is refunded"),
            BobState::XmrRedeemConstructed { .. } => write!(f, "xmr redeem tx is constructed"),
            BobState::XmrRedeemPublished { .. } => write!(f, "xmr redeem tx is published"),
            BobState::XmrRedeemed { .. } => write!(f, "xmr is redeemed"),
            BobState::BtcPunished { .. } => write!(f, "btc is punished"),
            BobState::BtcEarlyRefunded { .. } => write!(f, "btc is early refunded"),
            BobState::BtcPartiallyRefunded { .. } => write!(f, "btc is partially refunded"),
            BobState::BtcReclaimPublished { .. } => write!(f, "btc amnesty is published"),
            BobState::BtcReclaimConfirmed { .. } => write!(f, "btc amnesty is confirmed"),
            BobState::WaitingForReclaimTimelockExpiration { .. } => {
                write!(f, "waiting for remaining refund timelock to expire")
            }
            BobState::ReclaimTimelockExpired { .. } => {
                write!(f, "remaining refund timelock expired")
            }
            BobState::BtcWithholdPublished { .. } => write!(f, "btc withhold is published"),
            BobState::BtcWithheld { .. } => write!(f, "btc is withheld"),
            BobState::BtcMercyPublished { .. } => {
                write!(f, "btc mercy is published")
            }
            BobState::BtcMercyConfirmed { .. } => {
                write!(f, "btc mercy is confirmed")
            }
            BobState::SafelyAborted => write!(f, "safely aborted"),
        }
    }
}

impl fmt::Display for RefundType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefundType::Full => write!(f, "full btc refund"),
            RefundType::Partial { .. } => write!(f, "partial btc refund"),
        }
    }
}

impl BobState {
    pub fn is_at_or_past_btc_locked(&self) -> bool {
        !matches!(
            self,
            Self::Started { .. }
                | Self::SwapSetupCompleted(_)
                | Self::BtcLockReadyToPublish { .. }
                | Self::SafelyAborted
        )
    }

    /// Progress within the current state, for states that have meaningful
    /// internal progress; `None` for atomic states.
    pub fn substate(&self) -> Option<String> {
        match self {
            BobState::EncSigReadyToBeSent {
                hermes, p2p_sent, ..
            } => Some(format!("p2p sent: {p2p_sent}, hermes: {hermes}")),
            _ => None,
        }
    }

    /// Fetch the expired timelocks for the swap.
    /// Depending on the State, there are no locks to expire.
    pub async fn expired_timelocks(
        &self,
        bitcoin_wallet: Arc<dyn bitcoin_wallet::BitcoinWallet>,
    ) -> Result<Option<ExpiredTimelocks>> {
        Ok(match self.clone() {
            BobState::Started { .. }
            | BobState::BtcLockReadyToPublish { .. }
            | BobState::SafelyAborted
            | BobState::SwapSetupCompleted(_) => None,
            BobState::BtcLocked { state3: state, .. }
            | BobState::XmrLockTransactionCandidate { state, .. } => {
                Some(state.expired_timelock(bitcoin_wallet.as_ref()).await?)
            }
            BobState::XmrLockTransactionSeen { state, .. }
            | BobState::WaitingForCancelTimelockExpiration { state, .. } => {
                Some(state.expired_timelock(bitcoin_wallet.as_ref()).await?)
            }
            BobState::XmrLocked(state)
            | BobState::EncSigReadyToBeSent { state, .. }
            | BobState::EncSigSent { state, .. } => {
                Some(state.expired_timelock(bitcoin_wallet.as_ref()).await?)
            }
            BobState::CancelTimelockExpired(state)
            | BobState::BtcCancelPublished(state)
            | BobState::BtcCancelled(state)
            | BobState::BtcRefundPublished(state)
            | BobState::BtcEarlyRefundPublished(state)
            | BobState::BtcPartialRefundPublished(state)
            | BobState::BtcPartiallyRefunded(state)
            | BobState::BtcReclaimPublished(state)
            | BobState::BtcReclaimConfirmed(state)
            | BobState::WaitingForReclaimTimelockExpiration(state)
            | BobState::ReclaimTimelockExpired(state)
            | BobState::BtcWithholdPublished(state)
            | BobState::BtcWithheld(state)
            | BobState::BtcMercyPublished(state) => {
                Some(state.expired_timelock(bitcoin_wallet.as_ref()).await?)
            }
            BobState::BtcPunished { .. } => Some(ExpiredTimelocks::Punish),
            BobState::BtcMercyConfirmed(_) => Some(ExpiredTimelocks::RemainingRefund),
            BobState::BtcRefunded(_)
            | BobState::BtcEarlyRefunded { .. }
            | BobState::BtcRedeemed(_)
            | BobState::XmrRedeemConstructed { .. }
            | BobState::XmrRedeemPublished { .. }
            | BobState::XmrRedeemed { .. } => None,
        })
    }
}

pub fn is_swap_complete(state: &BobState) -> bool {
    matches!(
        state,
        BobState::BtcRefunded(..)
            | BobState::BtcEarlyRefunded { .. }
            | BobState::BtcReclaimConfirmed { .. }
            | BobState::BtcMercyConfirmed { .. }
            | BobState::XmrRedeemed { .. }
            | BobState::SafelyAborted
    )
}

#[allow(non_snake_case)]
#[derive(Clone, Debug, PartialEq)]
pub struct State0 {
    swap_id: Uuid,
    b: bitcoin::SecretKey,
    s_b: monero::Scalar,
    S_b_monero: monero_oxide_ext::PublicKey,
    S_b_bitcoin: bitcoin::PublicKey,
    v_b: monero::PrivateViewKey,
    dleq_proof_s_b: CrossCurveDLEQProof,
    btc: bitcoin::Amount,
    xmr: monero::Amount,
    cancel_timelock: CancelTimelock,
    punish_timelock: PunishTimelock,
    remaining_refund_timelock: Option<RemainingRefundTimelock>,
    refund_address: bitcoin::Address,
    fee_limits: bitcoin::SwapFeeLimits,
    tx_lock_fee: bitcoin::Amount,
    /// `None` means the swap has no Apollo.
    tx_apollo_fee: Option<bitcoin::Amount>,
}

impl State0 {
    #[allow(clippy::too_many_arguments)]
    pub fn new<R: RngCore + CryptoRng>(
        swap_id: Uuid,
        rng: &mut R,
        secret_keys: SwapSecretKeys,
        btc: bitcoin::Amount,
        xmr: monero::Amount,
        cancel_timelock: CancelTimelock,
        punish_timelock: PunishTimelock,
        remaining_refund_timelock: RemainingRefundTimelock,
        refund_address: bitcoin::Address,
        fee_limits: bitcoin::SwapFeeLimits,
        tx_lock_fee: bitcoin::Amount,
        tx_apollo_fee: Option<bitcoin::Amount>,
    ) -> Self {
        let SwapSecretKeys { b, s_b } = secret_keys;
        let v_b = monero::PrivateViewKey::new_random(rng);

        let (dleq_proof_s_b, (S_b_bitcoin, S_b_monero)) =
            CROSS_CURVE_PROOF_SYSTEM.prove(&s_b.into_dalek_ng(), rng);

        Self {
            swap_id,
            b,
            s_b,
            v_b,
            S_b_bitcoin: bitcoin::PublicKey::from(S_b_bitcoin),
            S_b_monero: S_b_monero.compress().into(),
            btc,
            xmr,
            dleq_proof_s_b,
            cancel_timelock,
            punish_timelock,
            remaining_refund_timelock: Some(remaining_refund_timelock),
            refund_address,
            fee_limits,
            tx_lock_fee,
            tx_apollo_fee,
        }
    }

    pub fn next_message(&self) -> Result<Message0> {
        Ok(Message0 {
            swap_id: self.swap_id,
            B: self.b.public(),
            S_b_monero: self.S_b_monero,
            S_b_bitcoin: self.S_b_bitcoin,
            dleq_proof_s_b: self.dleq_proof_s_b.clone(),
            v_b: self.v_b,
            refund_address: self.refund_address.clone(),
        })
    }

    pub async fn receive(
        self,
        wallet: &dyn bitcoin_wallet::BitcoinWallet,
        msg: Message1,
    ) -> Result<State1> {
        let fees = crate::common::calculate_swap_fees(
            bitcoin::SwapFeeInputs {
                a: msg.A,
                b: self.b.public(),
                redeem_address: &msg.redeem_address,
                refund_address: &self.refund_address,
                punish_address: &msg.punish_address,
                lock_amount: self.btc,
                redeem_multiplier: msg.redeem_multiplier,
                deposit: msg.amnesty_amount,
            },
            msg.fee_rate,
            self.fee_limits,
        )?;

        let valid = CROSS_CURVE_PROOF_SYSTEM.verify(
            &msg.dleq_proof_s_a,
            (msg.S_a_bitcoin.into(), msg.S_a_monero.decompress_ng()),
        );

        if !valid {
            bail!(crate::common::SetupValidationError::InvalidDleqProof)
        }

        // The Apollo output goes to the internal wallet because that wallet signs the Apollo transaction.
        let apollo = match self.tx_apollo_fee {
            Some(tx_apollo_fee) => Some((wallet.new_address().await?, tx_apollo_fee)),
            None => None,
        };
        let tx_lock = swap_core::bitcoin::TxLock::new(
            wallet,
            self.btc,
            self.tx_lock_fee,
            msg.A,
            self.b.public(),
            self.refund_address.clone(),
            apollo,
        )
        .await?;

        let tx_lock_psbt: swap_core::bitcoin::PartiallySignedTransaction = tx_lock.clone().into();
        let tx_lock_proofs = wallet
            .prove_utxo_ownership(
                &tx_lock_psbt,
                crate::common::tx_lock_ownership_challenge(
                    self.swap_id,
                    msg.A,
                    self.b.public(),
                    tx_lock.txid(),
                ),
            )
            .context("Failed to prove ownership of TxLock inputs")?;

        let v = msg.v_a + self.v_b;

        Ok(State1 {
            A: msg.A,
            b: self.b,
            s_b: self.s_b,
            S_a_monero: msg.S_a_monero,
            S_a_bitcoin: msg.S_a_bitcoin,
            v,
            xmr: self.xmr,
            btc_amnesty_amount: Some(msg.amnesty_amount),
            cancel_timelock: self.cancel_timelock,
            punish_timelock: self.punish_timelock,
            remaining_refund_timelock: self.remaining_refund_timelock,
            refund_address: self.refund_address,
            redeem_address: msg.redeem_address,
            punish_address: msg.punish_address,
            tx_lock,
            tx_lock_proofs,
            tx_redeem_fee: fees.redeem,
            tx_refund_fee: fees.base,
            tx_partial_refund_fee: Some(fees.base),
            tx_reclaim_fee: Some(fees.base),
            tx_withhold_fee: Some(fees.base),
            tx_mercy_fee: Some(fees.base),
            tx_punish_fee: fees.base,
            tx_cancel_fee: fees.base,
            cancel_refund_version: bitcoin::CancelRefundVersion::Truc,
        })
    }
}

#[allow(non_snake_case)]
#[derive(Debug)]
pub struct State1 {
    A: bitcoin::PublicKey,
    b: bitcoin::SecretKey,
    s_b: monero::Scalar,
    S_a_monero: monero_oxide_ext::PublicKey,
    S_a_bitcoin: bitcoin::PublicKey,
    v: monero::PrivateViewKey,
    xmr: monero::Amount,
    btc_amnesty_amount: Option<bitcoin::Amount>,
    cancel_timelock: CancelTimelock,
    punish_timelock: PunishTimelock,
    remaining_refund_timelock: Option<RemainingRefundTimelock>,
    refund_address: bitcoin::Address,
    redeem_address: bitcoin::Address,
    punish_address: bitcoin::Address,
    tx_lock: bitcoin::TxLock,
    tx_lock_proofs: Vec<utxo_ownership_proof::OwnershipProof>,
    tx_partial_refund_fee: Option<bitcoin::Amount>,
    tx_reclaim_fee: Option<bitcoin::Amount>,
    tx_withhold_fee: Option<bitcoin::Amount>,
    tx_mercy_fee: Option<bitcoin::Amount>,
    tx_redeem_fee: bitcoin::Amount,
    tx_refund_fee: bitcoin::Amount,
    tx_punish_fee: bitcoin::Amount,
    tx_cancel_fee: bitcoin::Amount,
    cancel_refund_version: bitcoin::CancelRefundVersion,
}

impl State1 {
    pub fn next_message(&self) -> Message2 {
        Message2 {
            tx_lock_psbt: self.tx_lock.clone().into(),
            tx_lock_proofs: self.tx_lock_proofs.clone(),
        }
    }

    pub fn receive(self, msg: Message3) -> Result<State2> {
        let tx_cancel = TxCancel::new(
            &self.tx_lock,
            self.cancel_timelock,
            self.A,
            self.b.public(),
            self.tx_cancel_fee,
            self.cancel_refund_version,
        )?;

        bitcoin::verify_sig(&self.A, &tx_cancel.digest(), &msg.tx_cancel_sig)
            .context("Couldn't verify Alice's signatures on TxCancel")?;

        // Depending on which signatures we get, verify and store them
        let refund_signatures = match (
            msg.tx_full_refund_encsig,
            msg.tx_partial_refund_encsig,
            msg.tx_reclaim_sig,
        ) {
            // We got the encrypted signature for the full refund - awesome
            (Some(tx_full_refund_encsig), _, _) => {
                let tx_full_refund =
                    TxFullRefund::new(&tx_cancel, &self.refund_address, self.tx_refund_fee);
                bitcoin::verify_encsig(
                    self.A,
                    bitcoin::PublicKey::from(self.s_b.to_secpfun_scalar()),
                    &tx_full_refund.digest(),
                    &tx_full_refund_encsig,
                )
                .context("Couldn't verify Alice's signature on TxFullRefund")?;

                RefundSignatures::Legacy {
                    tx_full_refund_encsig,
                }
            }
            // We got the encrypted signatures for the partial refund path.
            (None, Some(tx_partial_refund_encsig), Some(tx_reclaim_sig)) => {
                let tx_partial_refund = TxPartialRefund::new(
                    &tx_cancel,
                    &self.refund_address,
                    self.A,
                    self.b.public(),
                    self.btc_amnesty_amount
                        .context("Missing btc_amnesty_amount")?,
                    self.tx_partial_refund_fee
                        .context("Missing tx_partial_refund_fee")?,
                )?;
                bitcoin::verify_encsig(
                    self.A,
                    bitcoin::PublicKey::from(self.s_b.to_secpfun_scalar()),
                    &tx_partial_refund.digest(),
                    &tx_partial_refund_encsig,
                )?;

                let tx_reclaim = TxReclaim::new(
                    &tx_partial_refund,
                    &self.refund_address,
                    self.tx_reclaim_fee.context("missing tx_reclaim_fee")?,
                    self.remaining_refund_timelock
                        .context("missing remaining_refund_timelock")?,
                )?;
                bitcoin::verify_sig(&self.A, &tx_reclaim.digest(), &tx_reclaim_sig)?;

                RefundSignatures::Partial {
                    tx_partial_refund_encsig,
                    tx_reclaim_sig,
                }
            }
            (_, _, _) => anyhow::bail!(
                "Alice sent us neither TxFullRefund encsig nor signatures for the partial refund path"
            ),
        };

        Ok(State2 {
            A: self.A,
            b: self.b,
            s_b: self.s_b,
            S_a_monero: self.S_a_monero,
            S_a_bitcoin: self.S_a_bitcoin,
            v: self.v,
            xmr: self.xmr,
            btc_amnesty_amount: self.btc_amnesty_amount,
            cancel_timelock: self.cancel_timelock,
            punish_timelock: self.punish_timelock,
            remaining_refund_timelock: self.remaining_refund_timelock,
            refund_address: self.refund_address,
            redeem_address: self.redeem_address,
            punish_address: self.punish_address,
            tx_lock: self.tx_lock,
            tx_cancel_sig_a: msg.tx_cancel_sig,
            refund_signatures,
            tx_redeem_fee: self.tx_redeem_fee,
            tx_refund_fee: self.tx_refund_fee,
            tx_partial_refund_fee: self.tx_partial_refund_fee,
            tx_reclaim_fee: self.tx_reclaim_fee,
            tx_withhold_fee: self.tx_withhold_fee,
            tx_mercy_fee: self.tx_mercy_fee,
            tx_punish_fee: self.tx_punish_fee,
            tx_cancel_fee: self.tx_cancel_fee,
            cancel_refund_version: self.cancel_refund_version,
            quoted_price: None,
        })
    }
}

#[allow(non_snake_case)]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct State2 {
    A: bitcoin::PublicKey,
    b: bitcoin::SecretKey,
    #[serde(with = "swap_serde::monero::scalar")]
    s_b: monero::Scalar,
    S_a_monero: monero_oxide_ext::PublicKey,
    S_a_bitcoin: bitcoin::PublicKey,
    v: monero::PrivateViewKey,
    pub xmr: monero::Amount,
    pub btc_amnesty_amount: Option<bitcoin::Amount>,
    pub cancel_timelock: CancelTimelock,
    pub punish_timelock: PunishTimelock,
    remaining_refund_timelock: Option<RemainingRefundTimelock>,
    #[serde(with = "address_serde")]
    pub refund_address: bitcoin::Address,
    #[serde(with = "address_serde")]
    redeem_address: bitcoin::Address,
    #[serde(with = "address_serde")]
    punish_address: bitcoin::Address,
    pub tx_lock: bitcoin::TxLock,
    tx_cancel_sig_a: Signature,
    /// This field was changed in [#675](https://github.com/eigenwallet/core/pull/675).
    /// It boils down to the same json except that it now may also contain a partial refund signature.
    #[serde(flatten)]
    pub refund_signatures: RefundSignatures,
    tx_redeem_fee: bitcoin::Amount,
    tx_punish_fee: bitcoin::Amount,
    pub tx_refund_fee: bitcoin::Amount,
    pub tx_cancel_fee: bitcoin::Amount,
    #[serde(default)]
    cancel_refund_version: bitcoin::CancelRefundVersion,
    tx_partial_refund_fee: Option<bitcoin::Amount>,
    tx_reclaim_fee: Option<bitcoin::Amount>,
    tx_withhold_fee: Option<bitcoin::Amount>,
    tx_mercy_fee: Option<bitcoin::Amount>,
    /// The price of the quote the taker accepted.
    /// `None` for swaps that were started before the price was recorded.
    #[serde(default)]
    pub quoted_price: Option<bitcoin::Amount>,
}

impl State2 {
    pub fn with_quoted_price(mut self, quoted_price: Option<bitcoin::Amount>) -> Self {
        self.quoted_price = quoted_price;
        self
    }

    pub fn next_message(&self) -> Result<Message4> {
        let tx_cancel = TxCancel::new(
            &self.tx_lock,
            self.cancel_timelock,
            self.A,
            self.b.public(),
            self.tx_cancel_fee,
            self.cancel_refund_version,
        )
        .expect("valid cancel tx");

        let tx_cancel_sig = self.b.sign(tx_cancel.digest());

        let tx_punish = bitcoin::TxPunish::new(
            &tx_cancel,
            &self.punish_address,
            self.punish_timelock,
            self.tx_punish_fee,
        );
        let tx_punish_sig = self.b.sign(tx_punish.digest());

        let tx_early_refund =
            bitcoin::TxEarlyRefund::new(&self.tx_lock, &self.refund_address, self.tx_refund_fee);

        let tx_early_refund_sig = self.b.sign(tx_early_refund.digest());

        // We can only construct a valid TxReclaim/TxWithhold/TxMercy when the amnesty amount
        // is greater than zero. Thus we only send our signatures for them if that is the case.
        // Alice accepts this because she sent us her signature for TxFullRefund already anyway.
        let (tx_reclaim_sig, tx_withhold_sig, tx_mercy_sig) =
            if self.btc_amnesty_amount.unwrap_or(bitcoin::Amount::ZERO) == bitcoin::Amount::ZERO {
                (None, None, None)
            } else {
                let tx_partial_refund = TxPartialRefund::new(
                    &tx_cancel,
                    &self.refund_address,
                    self.A,
                    self.b.public(),
                    self.btc_amnesty_amount
                        .context("missing btc_amnesty_amount")?,
                    self.tx_partial_refund_fee
                        .context("missing tx_partial_refund_fee")?,
                )
                .context("Couldn't construct TxPartialRefund")?;
                let tx_reclaim = TxReclaim::new(
                    &tx_partial_refund,
                    &self.refund_address,
                    self.tx_reclaim_fee.context("Missing tx_reclaim_fee")?,
                    self.remaining_refund_timelock
                        .context("missing remaining_refund_timelock")?,
                )?;
                let tx_reclaim_sig = self.b.sign(tx_reclaim.digest());

                let tx_withhold = TxWithhold::new(
                    &tx_partial_refund,
                    self.A,
                    self.b.public(),
                    self.tx_withhold_fee.context("Missing tx_withhold_fee")?,
                )?;
                let tx_withhold_sig = self.b.sign(tx_withhold.digest());

                let tx_mercy = TxMercy::new(
                    &tx_withhold,
                    &self.refund_address,
                    self.tx_mercy_fee.context("Missing tx_mercy_fee")?,
                );
                let tx_mercy_sig = self.b.sign(tx_mercy.digest());

                (
                    Some(tx_reclaim_sig),
                    Some(tx_withhold_sig),
                    Some(tx_mercy_sig),
                )
            };

        Ok(Message4 {
            tx_punish_sig,
            tx_cancel_sig,
            tx_early_refund_sig,
            tx_reclaim_sig,
            tx_withhold_sig,
            tx_mercy_sig,
        })
    }

    pub async fn lock_btc(self) -> Result<(State3, TxLock)> {
        Ok((
            State3 {
                A: self.A,
                b: self.b,
                s_b: self.s_b,
                S_a_monero: self.S_a_monero,
                S_a_bitcoin: self.S_a_bitcoin,
                v: self.v,
                xmr: self.xmr,
                btc_amnesty_amount: self.btc_amnesty_amount,
                cancel_timelock: self.cancel_timelock,
                punish_timelock: self.punish_timelock,
                remaining_refund_timelock: self.remaining_refund_timelock,
                refund_address: self.refund_address,
                redeem_address: self.redeem_address,
                tx_lock: self.tx_lock.clone(),
                tx_cancel_sig_a: self.tx_cancel_sig_a,
                refund_signatures: self.refund_signatures,
                tx_redeem_fee: self.tx_redeem_fee,
                tx_refund_fee: self.tx_refund_fee,
                tx_partial_refund_fee: self.tx_partial_refund_fee,
                tx_reclaim_fee: self.tx_reclaim_fee,
                tx_withhold_fee: self.tx_withhold_fee,
                tx_mercy_fee: self.tx_mercy_fee,
                tx_punish_fee: self.tx_punish_fee,
                tx_cancel_fee: self.tx_cancel_fee,
                cancel_refund_version: self.cancel_refund_version,
                punish_address: self.punish_address,
            },
            self.tx_lock,
        ))
    }
}

#[allow(non_snake_case)]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct State3 {
    A: bitcoin::PublicKey,
    b: bitcoin::SecretKey,
    #[serde(with = "swap_serde::monero::scalar")]
    s_b: monero::Scalar,
    S_a_monero: monero_oxide_ext::PublicKey,
    S_a_bitcoin: bitcoin::PublicKey,
    v: monero::PrivateViewKey,
    xmr: monero::Amount,
    btc_amnesty_amount: Option<bitcoin::Amount>,
    pub cancel_timelock: CancelTimelock,
    punish_timelock: PunishTimelock,
    remaining_refund_timelock: Option<RemainingRefundTimelock>,
    #[serde(with = "address_serde")]
    refund_address: bitcoin::Address,
    #[serde(with = "address_serde")]
    redeem_address: bitcoin::Address,
    pub tx_lock: bitcoin::TxLock,
    tx_cancel_sig_a: Signature,
    /// The (encrypted) signatures Alice sent us for the Bitcoin refund transaction(s).
    ///
    /// This field was changed in [#675](https://github.com/eigenwallet/core/pull/675).
    /// It boils down to the same json except that it now may also contain a partial refund signature.
    #[serde(flatten)]
    pub refund_signatures: RefundSignatures,
    tx_redeem_fee: bitcoin::Amount,
    tx_refund_fee: bitcoin::Amount,
    tx_partial_refund_fee: Option<bitcoin::Amount>,
    tx_reclaim_fee: Option<bitcoin::Amount>,
    tx_withhold_fee: Option<bitcoin::Amount>,
    tx_mercy_fee: Option<bitcoin::Amount>,
    tx_punish_fee: bitcoin::Amount,
    tx_cancel_fee: bitcoin::Amount,
    #[serde(default)]
    cancel_refund_version: bitcoin::CancelRefundVersion,
    #[serde(with = "address_serde")]
    punish_address: bitcoin::Address,
}

impl State3 {
    pub fn refund_address(&self) -> &bitcoin::Address {
        &self.refund_address
    }

    pub fn xmr_view_keys(&self) -> (monero_oxide_ext::PublicKey, monero::PrivateViewKey) {
        let S_b_monero = monero_oxide_ext::PublicKey::from_private_key(
            &monero_oxide_ext::PrivateKey::from_scalar(self.s_b),
        );
        let S = self.S_a_monero + S_b_monero;

        (S, self.v)
    }

    pub fn xmr_amount(&self) -> monero::Amount {
        self.xmr
    }

    pub fn punish_timelock(&self) -> PunishTimelock {
        self.punish_timelock
    }

    pub fn tx_cancel_fee(&self) -> bitcoin::Amount {
        self.tx_cancel_fee
    }

    pub fn tx_refund_fee(&self) -> bitcoin::Amount {
        self.tx_refund_fee
    }

    /// View keys of the Hermes wallet (spend key `s_b`, view key `v`).
    pub fn hermes_view_keys(&self) -> (monero_oxide_ext::PublicKey, monero::PrivateViewKey) {
        let S_b_monero = monero_oxide_ext::PublicKey::from_private_key(
            &monero_oxide_ext::PrivateKey::from_scalar(self.s_b),
        );

        (S_b_monero, self.v)
    }

    pub fn xmr_locked(
        self,
        monero_wallet_restore_blockheight: BlockHeight,
        lock_transfer_proof: TransferProofMaybeWithTxKey,
        hermes_amount: Option<monero::Amount>,
    ) -> State4 {
        State4 {
            A: self.A,
            b: self.b,
            s_b: self.s_b,
            S_a_bitcoin: self.S_a_bitcoin,
            v: self.v,
            xmr: self.xmr,
            btc_amnesty_amount: self.btc_amnesty_amount,
            cancel_timelock: self.cancel_timelock,
            punish_timelock: self.punish_timelock,
            remaining_refund_timelock: self.remaining_refund_timelock,
            refund_address: self.refund_address,
            redeem_address: self.redeem_address,
            tx_lock: self.tx_lock,
            tx_cancel_sig_a: self.tx_cancel_sig_a,
            refund_signatures: self.refund_signatures,
            monero_wallet_restore_blockheight,
            lock_transfer_proof,
            hermes_amount,
            S_a_monero: Some(self.S_a_monero),
            tx_redeem_fee: self.tx_redeem_fee,
            tx_refund_fee: self.tx_refund_fee,
            tx_cancel_fee: self.tx_cancel_fee,
            cancel_refund_version: self.cancel_refund_version,
            tx_partial_refund_fee: self.tx_partial_refund_fee,
            tx_reclaim_fee: self.tx_reclaim_fee,
            tx_withhold_fee: self.tx_withhold_fee,
            tx_mercy_fee: self.tx_mercy_fee,
            tx_punish_fee: self.tx_punish_fee,
            punish_address: self.punish_address,
        }
    }

    pub fn cancel(&self, monero_wallet_restore_blockheight: BlockHeight) -> State6 {
        State6 {
            A: self.A,
            b: self.b.clone(),
            s_b: self.s_b,
            v: self.v,
            monero_wallet_restore_blockheight,
            cancel_timelock: self.cancel_timelock,
            punish_timelock: self.punish_timelock,
            remaining_refund_timelock: self.remaining_refund_timelock,
            refund_address: self.refund_address.clone(),
            tx_lock: self.tx_lock.clone(),
            tx_cancel_sig_a: self.tx_cancel_sig_a.clone(),
            refund_signatures: self.refund_signatures.clone(),
            tx_refund_fee: self.tx_refund_fee,
            tx_cancel_fee: self.tx_cancel_fee,
            cancel_refund_version: self.cancel_refund_version,
            tx_partial_refund_fee: self.tx_partial_refund_fee,
            tx_reclaim_fee: self.tx_reclaim_fee,
            tx_withhold_fee: self.tx_withhold_fee,
            tx_mercy_fee: self.tx_mercy_fee,
            tx_punish_fee: self.tx_punish_fee,
            punish_address: self.punish_address.clone(),
            xmr: self.xmr,
            btc_amnesty_amount: self.btc_amnesty_amount,
            S_a_monero: Some(self.S_a_monero),
            S_a_bitcoin: Some(self.S_a_bitcoin),
            redeem_address: Some(self.redeem_address.clone()),
            tx_redeem_fee: Some(self.tx_redeem_fee),
        }
    }

    pub fn tx_lock_id(&self) -> bitcoin::Txid {
        self.tx_lock.txid()
    }

    pub async fn expired_timelock(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<ExpiredTimelocks> {
        let tx_cancel = TxCancel::new(
            &self.tx_lock,
            self.cancel_timelock,
            self.A,
            self.b.public(),
            self.tx_cancel_fee,
            self.cancel_refund_version,
        )?;

        let tx_lock_status = bitcoin_wallet.status_of_script(&self.tx_lock).await?;
        let tx_cancel_status = bitcoin_wallet.status_of_script(&tx_cancel).await?;
        let tx_partial_refund_status =
            if let (Some(btc_amnesty_amount), Some(tx_partial_refund_fee)) =
                (self.btc_amnesty_amount, self.tx_partial_refund_fee)
            {
                let tx = TxPartialRefund::new(
                    &tx_cancel,
                    &self.refund_address,
                    self.A,
                    self.b.public(),
                    btc_amnesty_amount,
                    tx_partial_refund_fee,
                )?;
                Some(bitcoin_wallet.status_of_script(&tx).await?)
            } else {
                None
            };

        Ok(current_epoch(
            self.cancel_timelock,
            self.punish_timelock,
            self.remaining_refund_timelock,
            tx_lock_status,
            tx_cancel_status,
            tx_partial_refund_status,
        ))
    }

    pub fn construct_tx_early_refund(&self) -> bitcoin::TxEarlyRefund {
        bitcoin::TxEarlyRefund::new(&self.tx_lock, &self.refund_address, self.tx_refund_fee)
    }

    pub async fn check_for_tx_early_refund(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<Option<Arc<Transaction>>> {
        let tx_early_refund = self.construct_tx_early_refund();
        let tx = bitcoin_wallet
            .get_raw_transaction(tx_early_refund.txid())
            .await
            .context("Failed to check for existence of tx_early_refund")?;

        Ok(tx)
    }

    pub async fn is_tx_lock_published(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<bool> {
        let tx_lock = self.tx_lock.clone();
        let tx = bitcoin_wallet.get_raw_transaction(tx_lock.txid()).await?;

        Ok(tx.is_some())
    }
}

#[allow(non_snake_case)]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct State4 {
    A: bitcoin::PublicKey,
    b: bitcoin::SecretKey,
    #[serde(with = "swap_serde::monero::scalar")]
    s_b: monero::Scalar,
    S_a_bitcoin: bitcoin::PublicKey,
    #[serde(default)]
    S_a_monero: Option<monero_oxide_ext::PublicKey>,
    v: monero::PrivateViewKey,
    xmr: monero::Amount,
    btc_amnesty_amount: Option<bitcoin::Amount>,
    pub cancel_timelock: CancelTimelock,
    punish_timelock: PunishTimelock,
    remaining_refund_timelock: Option<RemainingRefundTimelock>,
    #[serde(with = "address_serde")]
    refund_address: bitcoin::Address,
    #[serde(with = "address_serde")]
    redeem_address: bitcoin::Address,
    pub tx_lock: bitcoin::TxLock,
    tx_cancel_sig_a: Signature,
    /// This field was changed in [#675](https://github.com/eigenwallet/core/pull/675).
    /// It boils down to the same json except that it now may also contain a partial refund signature.
    #[serde(flatten)]
    refund_signatures: RefundSignatures,
    monero_wallet_restore_blockheight: BlockHeight,
    lock_transfer_proof: TransferProofMaybeWithTxKey,
    /// What Alice attached to the lock transaction to fund the Hermes
    /// transaction. None if she attached no Hermes output.
    #[serde(default)]
    hermes_amount: Option<monero::Amount>,
    #[serde(with = "::bitcoin::amount::serde::as_sat")]
    tx_redeem_fee: bitcoin::Amount,
    tx_refund_fee: bitcoin::Amount,
    tx_partial_refund_fee: Option<bitcoin::Amount>,
    tx_reclaim_fee: Option<bitcoin::Amount>,
    tx_withhold_fee: Option<bitcoin::Amount>,
    tx_mercy_fee: Option<bitcoin::Amount>,
    tx_punish_fee: bitcoin::Amount,
    tx_cancel_fee: bitcoin::Amount,
    #[serde(default)]
    cancel_refund_version: bitcoin::CancelRefundVersion,
    #[serde(with = "address_serde")]
    punish_address: bitcoin::Address,
}

impl State4 {
    pub async fn check_for_tx_redeem(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<Option<State5>> {
        let tx_redeem =
            bitcoin::TxRedeem::new(&self.tx_lock, &self.redeem_address, self.tx_redeem_fee);
        let tx_redeem_encsig = self.b.encsign(self.S_a_bitcoin, tx_redeem.digest());

        let tx_redeem_candidate = bitcoin_wallet.get_raw_transaction(tx_redeem.txid()).await?;

        if let Some(tx_redeem_candidate) = tx_redeem_candidate {
            let tx_redeem_sig =
                tx_redeem.extract_signature_by_key(tx_redeem_candidate, self.b.public())?;
            let s_a = bitcoin::recover(self.S_a_bitcoin, tx_redeem_sig, tx_redeem_encsig)?;
            let s_a = monero_oxide_ext::PrivateKey::from_scalar(
                monero::private_key_from_secp256k1_scalar(s_a.into()).into_monero_oxide(),
            );

            Ok(Some(State5 {
                s_a,
                s_b: self.s_b,
                v: self.v,
                xmr: self.xmr,
                btc_amnesty_amount: self.btc_amnesty_amount,
                tx_lock: self.tx_lock.clone(),
                monero_wallet_restore_blockheight: self.monero_wallet_restore_blockheight,
                lock_transfer_proof: self.lock_transfer_proof.clone(),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn tx_redeem_encsig(&self) -> bitcoin::EncryptedSignature {
        let tx_redeem =
            bitcoin::TxRedeem::new(&self.tx_lock, &self.redeem_address, self.tx_redeem_fee);
        self.b.encsign(self.S_a_bitcoin, tx_redeem.digest())
    }

    pub fn lock_transfer_proof(&self) -> TransferProofMaybeWithTxKey {
        self.lock_transfer_proof.clone()
    }

    pub fn private_view_key(&self) -> monero::PrivateViewKey {
        self.v
    }

    /// Whether Alice attached enough Monero to the lock transaction to pay
    /// the Hermes transaction's fee.
    pub fn hermes_funding_sufficient(&self) -> bool {
        self.hermes_amount
            .is_some_and(|amount| amount.as_pico() > HERMES_FUNDING_LOWER_BOUND_PICONERO)
    }

    /// Spend key of the Hermes wallet: our Monero spend key share `s_b`.
    pub fn hermes_wallet_spend_key(&self) -> monero_oxide_ext::PrivateKey {
        monero_oxide_ext::PrivateKey { scalar: self.s_b }
    }

    /// Address of the Hermes wallet, funded by Alice via the Monero lock
    /// transaction and spent by us for the Hermes transaction.
    pub fn hermes_wallet_address(
        &self,
        network: monero_address::Network,
    ) -> monero_address::MoneroAddress {
        let public_spend_key =
            monero_oxide_ext::PublicKey::from_private_key(&self.hermes_wallet_spend_key());

        monero_address::MoneroAddress::new(
            network,
            monero_address::AddressType::Legacy,
            public_spend_key.decompress(),
            self.v.public().0.decompress(),
        )
    }

    pub async fn watch_for_redeem_btc(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<State5> {
        let tx_redeem =
            bitcoin::TxRedeem::new(&self.tx_lock, &self.redeem_address, self.tx_redeem_fee);

        bitcoin_wallet
            .subscribe_to(Box::new(tx_redeem))
            .await
            .wait_until_seen()
            .await?;

        let state5 = self.check_for_tx_redeem(bitcoin_wallet).await?;

        state5.ok_or_else(|| {
            anyhow!("Bitcoin redeem transaction was not found in the chain even though we previously saw it in the mempool. Our Electrum server might have cleared its mempool?")
        })
    }

    pub async fn expired_timelock(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<ExpiredTimelocks> {
        let tx_cancel = TxCancel::new(
            &self.tx_lock,
            self.cancel_timelock,
            self.A,
            self.b.public(),
            self.tx_cancel_fee,
            self.cancel_refund_version,
        )?;

        let tx_lock_status = bitcoin_wallet.status_of_script(&self.tx_lock).await?;
        let tx_cancel_status = bitcoin_wallet.status_of_script(&tx_cancel).await?;
        let tx_partial_refund_status =
            if let (Some(btc_amnesty_amount), Some(tx_partial_refund_fee)) =
                (self.btc_amnesty_amount, self.tx_partial_refund_fee)
            {
                let tx = TxPartialRefund::new(
                    &tx_cancel,
                    &self.refund_address,
                    self.A,
                    self.b.public(),
                    btc_amnesty_amount,
                    tx_partial_refund_fee,
                )?;
                Some(bitcoin_wallet.status_of_script(&tx).await?)
            } else {
                None
            };

        Ok(current_epoch(
            self.cancel_timelock,
            self.punish_timelock,
            self.remaining_refund_timelock,
            tx_lock_status,
            tx_cancel_status,
            tx_partial_refund_status,
        ))
    }

    pub fn cancel(self) -> State6 {
        State6 {
            A: self.A,
            b: self.b,
            s_b: self.s_b,
            v: self.v,
            monero_wallet_restore_blockheight: self.monero_wallet_restore_blockheight,
            cancel_timelock: self.cancel_timelock,
            punish_timelock: self.punish_timelock,
            remaining_refund_timelock: self.remaining_refund_timelock,
            refund_address: self.refund_address,
            tx_lock: self.tx_lock,
            tx_cancel_sig_a: self.tx_cancel_sig_a,
            refund_signatures: self.refund_signatures,
            tx_refund_fee: self.tx_refund_fee,
            tx_cancel_fee: self.tx_cancel_fee,
            cancel_refund_version: self.cancel_refund_version,
            xmr: self.xmr,
            btc_amnesty_amount: self.btc_amnesty_amount,
            S_a_monero: self.S_a_monero,
            S_a_bitcoin: Some(self.S_a_bitcoin),
            redeem_address: Some(self.redeem_address),
            tx_redeem_fee: Some(self.tx_redeem_fee),
            tx_partial_refund_fee: self.tx_partial_refund_fee,
            tx_reclaim_fee: self.tx_reclaim_fee,
            tx_withhold_fee: self.tx_withhold_fee,
            tx_mercy_fee: self.tx_mercy_fee,
            tx_punish_fee: self.tx_punish_fee,
            punish_address: self.punish_address,
        }
    }

    pub fn construct_tx_early_refund(&self) -> bitcoin::TxEarlyRefund {
        bitcoin::TxEarlyRefund::new(&self.tx_lock, &self.refund_address, self.tx_refund_fee)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct State5 {
    #[serde(with = "swap_serde::monero::private_key")]
    s_a: monero_oxide_ext::PrivateKey,
    #[serde(with = "swap_serde::monero::scalar")]
    s_b: monero::Scalar,
    v: monero::PrivateViewKey,
    xmr: monero::Amount,
    btc_amnesty_amount: Option<bitcoin::Amount>,
    tx_lock: bitcoin::TxLock,
    pub monero_wallet_restore_blockheight: BlockHeight,
    pub lock_transfer_proof: TransferProofMaybeWithTxKey,
}

impl State5 {
    pub fn xmr_keys(&self) -> (monero_oxide_ext::PrivateKey, monero::PrivateViewKey) {
        let s_b = monero_oxide_ext::PrivateKey { scalar: self.s_b };
        let s = self.s_a + s_b;

        (s, self.v)
    }

    pub fn tx_lock_id(&self) -> bitcoin::Txid {
        self.tx_lock.txid()
    }
}

#[allow(non_snake_case)]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct State6 {
    A: bitcoin::PublicKey,
    b: bitcoin::SecretKey,
    #[serde(with = "swap_serde::monero::scalar")]
    s_b: monero::Scalar,
    v: monero::PrivateViewKey,
    #[serde(default)]
    S_a_monero: Option<monero_oxide_ext::PublicKey>,
    /// With `redeem_address` and `tx_redeem_fee`, this field lets Bob look for
    /// Alice's `TxRedeem` after the cancel timelock expires. `None` for states
    /// saved before these fields existed.
    #[serde(default)]
    S_a_bitcoin: Option<bitcoin::PublicKey>,
    #[serde(default, with = "address_serde::option")]
    redeem_address: Option<bitcoin::Address>,
    #[serde(default)]
    tx_redeem_fee: Option<bitcoin::Amount>,
    pub xmr: monero::Amount,
    /// How much of the locked Bitcoin will stay locked in case of a partial refund.
    /// May still be retrieve by publishing the `TxAmnesty` transaction.
    pub btc_amnesty_amount: Option<bitcoin::Amount>,
    pub monero_wallet_restore_blockheight: BlockHeight,
    pub cancel_timelock: CancelTimelock,
    punish_timelock: PunishTimelock,
    pub remaining_refund_timelock: Option<RemainingRefundTimelock>,
    #[serde(with = "address_serde")]
    refund_address: bitcoin::Address,
    pub tx_lock: bitcoin::TxLock,
    tx_cancel_sig_a: Signature,
    /// This field was changed in [#675](https://github.com/eigenwallet/core/pull/675).
    /// It boils down to the same json except that it now may also contain a partial refund signature.
    #[serde(flatten)]
    pub refund_signatures: RefundSignatures,
    pub tx_refund_fee: bitcoin::Amount,
    pub tx_cancel_fee: bitcoin::Amount,
    #[serde(default)]
    cancel_refund_version: bitcoin::CancelRefundVersion,
    pub tx_partial_refund_fee: Option<bitcoin::Amount>,
    pub tx_reclaim_fee: Option<bitcoin::Amount>,
    pub tx_withhold_fee: Option<bitcoin::Amount>,
    pub tx_mercy_fee: Option<bitcoin::Amount>,
    pub tx_punish_fee: bitcoin::Amount,
    #[serde(with = "address_serde")]
    pub punish_address: bitcoin::Address,
}

impl State6 {
    pub fn cancel_refund_version(&self) -> bitcoin::CancelRefundVersion {
        self.cancel_refund_version
    }

    /// Looks for Alice's `TxRedeem` on chain and returns the Monero key share `s_a` that it reveals.
    ///
    /// Returns `None` if `TxRedeem` is not on chain or the transaction reveals no key.
    /// Also returns `None`, without a chain query, if this state lacks the data
    /// to construct `TxRedeem` (states saved before these fields existed).
    pub async fn check_for_tx_redeem(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<Option<monero_oxide_ext::PrivateKey>> {
        let (Some(_), Some(redeem_address), Some(tx_redeem_fee)) =
            (self.S_a_bitcoin, &self.redeem_address, self.tx_redeem_fee)
        else {
            return Ok(None);
        };

        let tx_redeem = bitcoin::TxRedeem::new(&self.tx_lock, redeem_address, tx_redeem_fee);

        let Some(tx_redeem_candidate) = bitcoin_wallet
            .get_raw_transaction(tx_redeem.txid())
            .await
            .context("Failed to check for existence of tx_redeem")?
        else {
            return Ok(None);
        };

        Ok(self.s_a_from_redeem_candidate(tx_redeem_candidate))
    }

    fn s_a_from_redeem_candidate(
        &self,
        tx_redeem_candidate: Arc<Transaction>,
    ) -> Option<monero_oxide_ext::PrivateKey> {
        self.recover_s_a(tx_redeem_candidate)
            .inspect_err(|error| tracing::warn!(?error, "Skipping a TxRedeem candidate"))
            .ok()
    }

    /// Resolves when Alice's `TxRedeem` is on chain.
    /// Never resolves if this state lacks the data to construct `TxRedeem` (states saved before these fields existed).
    pub async fn wait_until_redeem_seen(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<()> {
        let (Some(_), Some(redeem_address), Some(tx_redeem_fee)) =
            (self.S_a_bitcoin, &self.redeem_address, self.tx_redeem_fee)
        else {
            return std::future::pending().await;
        };

        let tx_redeem = bitcoin::TxRedeem::new(&self.tx_lock, redeem_address, tx_redeem_fee);

        bitcoin_wallet
            .subscribe_to(Box::new(tx_redeem))
            .await
            .wait_until_seen()
            .await
            .context("Failed waiting for TxRedeem to be seen")
    }

    /// Gets `s_a` from the signature in a `TxRedeem` candidate.
    pub fn recover_s_a(
        &self,
        tx_redeem_candidate: Arc<Transaction>,
    ) -> Result<monero_oxide_ext::PrivateKey> {
        let (Some(S_a_bitcoin), Some(redeem_address), Some(tx_redeem_fee)) =
            (self.S_a_bitcoin, &self.redeem_address, self.tx_redeem_fee)
        else {
            bail!("Cannot construct tx_redeem from this state");
        };

        let tx_redeem = bitcoin::TxRedeem::new(&self.tx_lock, redeem_address, tx_redeem_fee);
        let tx_redeem_encsig = self.b.encsign(S_a_bitcoin, tx_redeem.digest());
        let tx_redeem_sig =
            tx_redeem.extract_signature_by_key(tx_redeem_candidate, self.b.public())?;
        let s_a = bitcoin::recover(S_a_bitcoin, tx_redeem_sig, tx_redeem_encsig)?;

        Ok(monero_oxide_ext::PrivateKey::from_scalar(
            monero::private_key_from_secp256k1_scalar(s_a.into()).into_monero_oxide(),
        ))
    }

    /// Returns the public spend key and private view key of the Monero lock address.
    /// The input is the `s_a` that Alice's `TxRedeem` reveals.
    pub fn xmr_view_keys(
        &self,
        s_a: &monero_oxide_ext::PrivateKey,
    ) -> (monero_oxide_ext::PublicKey, monero::PrivateViewKey) {
        let s_b = monero_oxide_ext::PrivateKey::from_scalar(self.s_b);
        let S = monero_oxide_ext::PublicKey::from_private_key(&(*s_a + s_b));

        (S, self.v)
    }

    /// Moves to [`State5`] after Alice's `TxRedeem` reveals `s_a` and Bob finds the Monero lock transaction.
    pub fn redeemed(
        &self,
        s_a: monero_oxide_ext::PrivateKey,
        lock_transfer_proof: TransferProofMaybeWithTxKey,
    ) -> State5 {
        State5 {
            s_a,
            s_b: self.s_b,
            v: self.v,
            xmr: self.xmr,
            btc_amnesty_amount: self.btc_amnesty_amount,
            tx_lock: self.tx_lock.clone(),
            monero_wallet_restore_blockheight: self.monero_wallet_restore_blockheight,
            lock_transfer_proof,
        }
    }

    pub async fn expired_timelock(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<ExpiredTimelocks> {
        let tx_cancel = TxCancel::new(
            &self.tx_lock,
            self.cancel_timelock,
            self.A,
            self.b.public(),
            self.tx_cancel_fee,
            self.cancel_refund_version,
        )?;

        let tx_lock_status = bitcoin_wallet.status_of_script(&self.tx_lock).await?;
        let tx_cancel_status = bitcoin_wallet.status_of_script(&tx_cancel).await?;
        // Only check partial refund status if we have the data to construct it
        // (old swaps won't have these fields)
        let tx_partial_refund_status =
            if let (Some(_), Some(_)) = (self.btc_amnesty_amount, self.tx_partial_refund_fee) {
                let tx = self.construct_tx_partial_refund()?;
                Some(bitcoin_wallet.status_of_script(&tx).await?)
            } else {
                None
            };

        Ok(current_epoch(
            self.cancel_timelock,
            self.punish_timelock,
            self.remaining_refund_timelock,
            tx_lock_status,
            tx_cancel_status,
            tx_partial_refund_status,
        ))
    }

    pub fn construct_tx_cancel(&self) -> Result<bitcoin::TxCancel> {
        bitcoin::TxCancel::new(
            &self.tx_lock,
            self.cancel_timelock,
            self.A,
            self.b.public(),
            self.tx_cancel_fee,
            self.cancel_refund_version,
        )
    }

    pub fn construct_tx_punish(&self) -> Result<bitcoin::TxPunish> {
        let tx_cancel = self.construct_tx_cancel()?;
        Ok(bitcoin::TxPunish::new(
            &tx_cancel,
            &self.punish_address,
            self.punish_timelock,
            self.tx_punish_fee,
        ))
    }

    pub async fn check_for_tx_cancel(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<Option<Arc<Transaction>>> {
        let tx_cancel = self.construct_tx_cancel()?;

        let tx = bitcoin_wallet
            .get_raw_transaction(tx_cancel.txid())
            .await
            .context("Failed to check for existence of tx_cancel")?;

        Ok(tx)
    }

    pub async fn submit_tx_cancel(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<(Txid, Subscription)> {
        let transaction = self
            .construct_tx_cancel()?
            .complete_as_bob(self.A, self.b.clone(), self.tx_cancel_sig_a.clone())
            .context("Failed to complete Bitcoin cancel transaction")?;

        let (tx_id, subscription) = bitcoin_wallet
            .ensure_broadcasted(transaction, "cancel")
            .await?;

        Ok((tx_id, subscription))
    }

    /// Construct the best refund transaction based on the refund signatures Alice has sent us.
    /// This is either `TxFullRefund` or `TxPartialRefund`.
    /// Returns the fully constructed and signed transaction along with the refund type.
    pub fn construct_best_bitcoin_refund_tx(&self) -> Result<(Transaction, RefundType)> {
        if self.refund_signatures.tx_full_refund_encsig().is_some() {
            tracing::debug!("Have the full refund signature, constructing full Bitcoin refund");
            let tx_full_refund = self
                .signed_full_refund_transaction()
                .context("Couldn't construct TxFullRefund")?;

            return Ok((tx_full_refund, RefundType::Full));
        }

        if self.refund_signatures.tx_partial_refund_encsig().is_some() {
            tracing::debug!(
                "Don't have the full refund signature, constructing partial Bitcoin refund"
            );

            let tx_partial_refund = self
                .signed_partial_refund_transaction()
                .context("Couldn't construct TxPartialRefund")?;
            let total_swap_amount = self.tx_lock.lock_amount();
            let btc_amnesty_amount = self.btc_amnesty_amount.context("Missing Bitcoin amnesty amount even though we don't have the full refund signature")?;

            return Ok((
                tx_partial_refund,
                RefundType::Partial {
                    total_swap_amount,
                    btc_amnesty_amount,
                },
            ));
        }

        unreachable!("We always have either the partial or full refund encsig");
    }

    pub fn construct_tx_refund(&self) -> Result<bitcoin::TxFullRefund> {
        let tx_cancel = self.construct_tx_cancel()?;

        let tx_refund =
            bitcoin::TxFullRefund::new(&tx_cancel, &self.refund_address, self.tx_refund_fee);

        Ok(tx_refund)
    }

    pub fn signed_full_refund_transaction(&self) -> Result<Transaction> {
        let tx_full_refund_encsig = self.refund_signatures.tx_full_refund_encsig().context(
            "Can't sign full refund transaction because we don't have the necessary signature",
        )?;

        let tx_refund = self.construct_tx_refund()?;

        let adaptor = Adaptor::<HashTranscript<Sha256>, Deterministic<Sha256>>::default();

        let sig_b = self.b.sign(tx_refund.digest());
        let sig_a = adaptor.decrypt_signature(&self.s_b.to_secpfun_scalar(), tx_full_refund_encsig);

        let signed_tx_refund =
            tx_refund.add_signatures((self.A, sig_a), (self.b.public(), sig_b))?;

        Ok(signed_tx_refund)
    }

    pub fn construct_tx_partial_refund(&self) -> Result<bitcoin::TxPartialRefund> {
        let tx_cancel = self.construct_tx_cancel()?;
        bitcoin::TxPartialRefund::new(
            &tx_cancel,
            &self.refund_address,
            self.A,
            self.b.public(),
            self.btc_amnesty_amount
                .context("Can't construct TxPartialRefund because btc_amnesty_amount is missing")?,
            self.tx_partial_refund_fee.context(
                "Can't construct TxPartialRefund because tx_partial_refund_fee is missing",
            )?,
        )
    }

    pub fn signed_partial_refund_transaction(&self) -> Result<Transaction> {
        let tx_partial_refund_encsig = self
            .refund_signatures
            .tx_partial_refund_encsig()
            .context("Can't finalize TxPartialRefund because Alice's encsig is missing")?;

        let tx_partial_refund = self.construct_tx_partial_refund()?;

        let adaptor = Adaptor::<HashTranscript<Sha256>, Deterministic<Sha256>>::default();

        let sig_b = self.b.sign(tx_partial_refund.digest());
        let sig_a =
            adaptor.decrypt_signature(&self.s_b.to_secpfun_scalar(), tx_partial_refund_encsig);

        let signed_tx_partial_refund =
            tx_partial_refund.add_signatures((self.A, sig_a), (self.b.public(), sig_b))?;

        Ok(signed_tx_partial_refund)
    }

    pub fn signed_amnesty_transaction(&self) -> Result<Transaction> {
        let tx_amnesty = self.construct_tx_amnesty()?;

        let sig_a = self.refund_signatures.tx_reclaim_sig().context(
            "Can't sign amnesty transaction because Alice's amnesty signature is missing",
        )?;
        let sig_b = self.b.sign(tx_amnesty.digest());

        let signed_tx_amnesty =
            tx_amnesty.add_signatures((self.A, sig_a), (self.b.public(), sig_b))?;

        Ok(signed_tx_amnesty)
    }

    pub fn construct_tx_amnesty(&self) -> Result<bitcoin::TxReclaim> {
        let tx_partial_refund = self.construct_tx_partial_refund()?;

        bitcoin::TxReclaim::new(
            &tx_partial_refund,
            &self.refund_address,
            self.tx_reclaim_fee
                .context("Can't construct TxReclaim because tx_reclaim_fee is missing")?,
            self.remaining_refund_timelock.context(
                "Can't construct TxReclaim because remaining_refund_timelock is missing",
            )?,
        )
    }

    pub fn construct_tx_withhold(&self) -> Result<bitcoin::TxWithhold> {
        let tx_partial_refund = self.construct_tx_partial_refund()?;
        bitcoin::TxWithhold::new(
            &tx_partial_refund,
            self.A,
            self.b.public(),
            self.tx_withhold_fee
                .context("Can't construct TxWithhold because tx_withhold_fee is missing")?,
        )
    }

    pub fn construct_tx_mercy(&self) -> Result<bitcoin::TxMercy> {
        let tx_withhold = self.construct_tx_withhold()?;
        Ok(bitcoin::TxMercy::new(
            &tx_withhold,
            &self.refund_address,
            self.tx_mercy_fee
                .context("Can't construct TxMercy because tx_mercy_fee is missing")?,
        ))
    }

    pub fn construct_tx_early_refund(&self) -> bitcoin::TxEarlyRefund {
        bitcoin::TxEarlyRefund::new(&self.tx_lock, &self.refund_address, self.tx_refund_fee)
    }

    pub fn tx_lock_id(&self) -> bitcoin::Txid {
        self.tx_lock.txid()
    }

    pub fn attempt_cooperative_redeem(
        &self,
        s_a: monero::Scalar,
        lock_transfer_proof: TransferProofMaybeWithTxKey,
    ) -> Result<State5> {
        let s_a = monero_oxide_ext::PrivateKey::from_scalar(s_a);

        let state5 = State5 {
            s_a,
            s_b: self.s_b,
            v: self.v,
            xmr: self.xmr,
            btc_amnesty_amount: self.btc_amnesty_amount,
            tx_lock: self.tx_lock.clone(),
            monero_wallet_restore_blockheight: self.monero_wallet_restore_blockheight,
            lock_transfer_proof,
        };

        // The combined spend key `s_a + s_b` must resolve to the lock's shared public
        // spend key `S_a + S_b`, otherwise Alice revealed a wrong key.
        if let Some(S_a_monero) = self.S_a_monero {
            let S_b_monero = monero_oxide_ext::PublicKey::from_private_key(
                &monero_oxide_ext::PrivateKey::from_scalar(self.s_b),
            );
            let (spend_key, _) = state5.xmr_keys();

            if monero_oxide_ext::PublicKey::from_private_key(&spend_key) != S_a_monero + S_b_monero
            {
                bail!("Alice revealed an incorrect cooperative redeem key");
            }
        }

        Ok(state5)
    }

    pub async fn check_for_tx_early_refund(
        &self,
        bitcoin_wallet: &dyn bitcoin_wallet::BitcoinWallet,
    ) -> Result<Option<Arc<Transaction>>> {
        let tx_early_refund = self.construct_tx_early_refund();

        let tx = bitcoin_wallet
            .get_raw_transaction(tx_early_refund.txid())
            .await
            .context("Failed to check for existence of tx_early_refund")?;

        Ok(tx)
    }
}

impl RefundSignatures {
    pub fn from_possibly_full_refund_sig(
        partial_refund_encsig: bitcoin::EncryptedSignature,
        full_refund_encsig: Option<bitcoin::EncryptedSignature>,
        reclaim_sig: bitcoin::Signature,
    ) -> Self {
        if let Some(full_refund_encsig) = full_refund_encsig {
            Self::Full {
                tx_partial_refund_encsig: partial_refund_encsig,
                tx_full_refund_encsig: full_refund_encsig,
                tx_reclaim_sig: reclaim_sig,
            }
        } else {
            Self::Partial {
                tx_partial_refund_encsig: partial_refund_encsig,
                tx_reclaim_sig: reclaim_sig,
            }
        }
    }

    pub fn tx_full_refund_encsig(&self) -> Option<bitcoin::EncryptedSignature> {
        match self {
            RefundSignatures::Partial { .. } => None,
            RefundSignatures::Full {
                tx_full_refund_encsig,
                ..
            } => Some(tx_full_refund_encsig.clone()),
            RefundSignatures::Legacy {
                tx_full_refund_encsig,
            } => Some(tx_full_refund_encsig.clone()),
        }
    }

    pub fn tx_partial_refund_encsig(&self) -> Option<bitcoin::EncryptedSignature> {
        match self {
            RefundSignatures::Partial {
                tx_partial_refund_encsig,
                ..
            } => Some(tx_partial_refund_encsig.clone()),
            RefundSignatures::Full {
                tx_partial_refund_encsig,
                ..
            } => Some(tx_partial_refund_encsig.clone()),
            RefundSignatures::Legacy { .. } => None,
        }
    }

    /// Returns Alice's signature for the amnesty transaction.
    /// Only available for new swaps (Partial/Full variants), not Legacy swaps.
    pub fn tx_reclaim_sig(&self) -> Option<bitcoin::Signature> {
        match self {
            RefundSignatures::Partial { tx_reclaim_sig, .. } => Some(tx_reclaim_sig.clone()),
            RefundSignatures::Full { tx_reclaim_sig, .. } => Some(tx_reclaim_sig.clone()),
            RefundSignatures::Legacy { .. } => None,
        }
    }

    pub fn has_full_refund_encsig(&self) -> bool {
        self.tx_full_refund_encsig().is_some()
    }

    pub fn has_partial_refund_encsig(&self) -> bool {
        self.tx_partial_refund_encsig().is_some()
    }
}
