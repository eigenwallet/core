#![allow(non_snake_case)]

use crate::bitcoin::{
    self, Address, Amount, PunishTimelock, Transaction, TxCancel, Txid, build_multisig_satisfier,
};
use ::bitcoin::sighash::SighashCache;
use ::bitcoin::{EcdsaSighashType, sighash::SegwitV0Sighash as Sighash};
use ::bitcoin::{ScriptBuf, Weight};
use anyhow::{Context, Result};
use bdk_wallet::miniscript::Descriptor;
use bitcoin_wallet::primitives::Watchable;

#[derive(Debug)]
pub struct TxPunish {
    pub(super) inner: Transaction,
    digest: Sighash,
    cancel_output_descriptor: Descriptor<::bitcoin::PublicKey>,
    watch_script: ScriptBuf,
}

impl TxPunish {
    pub fn new(
        tx_cancel: &TxCancel,
        punish_address: &Address,
        punish_timelock: PunishTimelock,
        spending_fee: Amount,
    ) -> Self {
        let tx_punish =
            tx_cancel.build_spend_transaction(punish_address, Some(punish_timelock), spending_fee);

        let digest = SighashCache::new(&tx_punish)
            .p2wsh_signature_hash(
                0, // Only one input: cancel transaction
                &tx_cancel
                    .output_descriptor
                    .script_code()
                    .expect("scriptcode"),
                tx_cancel.amount(),
                EcdsaSighashType::All,
            )
            .expect("sighash");

        Self {
            inner: tx_punish,
            digest,
            cancel_output_descriptor: tx_cancel.output_descriptor.clone(),
            watch_script: punish_address.script_pubkey(),
        }
    }

    pub fn digest(&self) -> Sighash {
        self.digest
    }

    pub fn txid(&self) -> Txid {
        self.inner.compute_txid()
    }

    pub fn complete(
        self,
        tx_punish_sig_bob: bitcoin::Signature,
        a: bitcoin::SecretKey,
        B: bitcoin::PublicKey,
    ) -> Result<Transaction> {
        let sig_a = a.sign(self.digest());
        let sig_b = tx_punish_sig_bob;

        let satisfier = build_multisig_satisfier((a.public(), sig_a), (B, sig_b))?;

        let mut tx_punish = self.inner;
        self.cancel_output_descriptor
            .satisfy(&mut tx_punish.input[0], satisfier)
            .context("Failed to satisfy inputs with given signatures")?;

        Ok(tx_punish)
    }

    // The amount of BTC sent to the punish address.
    pub fn amount(&self) -> Amount {
        self.inner
            .tx_out(0)
            .expect("TxPunish has exactly one output by construction")
            .value
    }

    pub fn weight() -> Weight {
        Weight::from_wu(548)
    }
}

impl Watchable for TxPunish {
    fn id(&self) -> Txid {
        self.inner.compute_txid()
    }

    fn script(&self) -> ScriptBuf {
        self.watch_script.clone()
    }
}
