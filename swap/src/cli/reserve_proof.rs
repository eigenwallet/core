
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use libp2p::PeerId;
use monero_wallet_ng::reserve_proof::ReserveProofError;
use swap_core::bitcoin;
use uuid::Uuid;

use crate::cli::EventLoopHandle;
use crate::cli::api::tauri_bindings::{
    ReserveProofProblem, ReserveProofVerificationStatus, TauriEmitter, TauriHandle,
    TauriSwapProgressEvent,
};
use crate::monero::{self, AmountExt};
use crate::network::quote::{BidQuote, ReserveProofWithAddress};

const MAX_ELAPSED_TIME: Duration = Duration::from_secs(180);

const MAX_NEW_QUOTES: u32 = 5;

const NEW_QUOTE_INTERVAL: Duration = Duration::from_secs(32);

const NETWORK_RETRY_INTERVAL: Duration = Duration::from_secs(5);

pub async fn verify_reserve_proof(
    monero_wallets: &monero::Wallets,
    event_loop_handle: &mut EventLoopHandle,
    tauri_handle: &Option<TauriHandle>,
    swap_id: Uuid,
    maker: PeerId,
    quote: &BidQuote,
    btc_amount: bitcoin::Amount,
) -> Result<(), ReserveProofProblem> {
    let mut verification = Verification {
        monero_wallets,
        event_loop_handle,
        tauri_handle,
        swap_id,
        maker,
        price: quote.price,
        btc_amount,
        last_problem: ReserveProofProblem::MoneroNodeUnreachable,
    };

    match tokio::time::timeout(
        MAX_ELAPSED_TIME,
        verification.run(quote.reserve_proof.clone()),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(verification.last_problem),
    }
}

struct Verification<'a> {
    monero_wallets: &'a monero::Wallets,
    event_loop_handle: &'a mut EventLoopHandle,
    tauri_handle: &'a Option<TauriHandle>,
    swap_id: Uuid,
    maker: PeerId,
    price: bitcoin::Amount,
    btc_amount: bitcoin::Amount,
    last_problem: ReserveProofProblem,
}

impl Verification<'_> {
    async fn run(
        &mut self,
        mut proof: Option<ReserveProofWithAddress>,
    ) -> Result<(), ReserveProofProblem> {
        for attempt in 1..=MAX_NEW_QUOTES {
            let Err(problem) = self.check_until_node_answers(proof.as_ref()).await else {
                return Ok(());
            };
            self.last_problem = problem;

            if attempt > 1 {
                self.wait_for_retry(NEW_QUOTE_INTERVAL).await;
            }

            proof = self.request_new_proof(problem, attempt).await;
        }

        self.check_until_node_answers(proof.as_ref()).await
    }

    async fn check_until_node_answers(
        &mut self,
        proof: Option<&ReserveProofWithAddress>,
    ) -> Result<(), ReserveProofProblem> {
        loop {
            self.last_problem = ReserveProofProblem::MoneroNodeUnreachable;
            self.emit(ReserveProofVerificationStatus::Verifying);

            match self.check(proof).await {
                Err(ReserveProofProblem::MoneroNodeUnreachable) => {
                    self.wait_for_retry(NETWORK_RETRY_INTERVAL).await;
                }
                result => return result,
            }
        }
    }

    async fn check(
        &self,
        proof: Option<&ReserveProofWithAddress>,
    ) -> Result<(), ReserveProofProblem> {
        let Some(proof) = proof else {
            tracing::warn!(maker = %self.maker, "The quote of the maker has no reserve proof");
            return Err(ReserveProofProblem::ProofMissing);
        };

        let message = self.maker.to_string();
        let reserve = self
            .monero_wallets
            .check_reserve_proof(&proof.address, &message, &proof.proof)
            .await
            .map_err(|err| {
                tracing::warn!(maker = %self.maker, error = %format!("{err:#}"), "Failed to verify the reserve proof of the maker");
                match err {
                    ReserveProofError::Invalid(_) => ReserveProofProblem::ProofInvalid,
                    ReserveProofError::Node(_) => ReserveProofProblem::MoneroNodeUnreachable,
                }
            })?;

        let unspent = monero::Amount::from_pico(reserve.unspent());
        let is_sufficient = unspent
            .max_bitcoin_for_price(self.price)
            .is_some_and(|max_btc| max_btc >= self.btc_amount);
        if !is_sufficient {
            tracing::warn!(maker = %self.maker, %unspent, btc_amount = %self.btc_amount, price = %self.price, "The reserve of the maker does not cover the swap");
            return Err(ReserveProofProblem::ReserveTooSmall);
        }

        tracing::info!(maker = %self.maker, %unspent, "Verified the reserve proof of the maker");
        Ok(())
    }

    async fn request_new_proof(
        &mut self,
        problem: ReserveProofProblem,
        attempt: u32,
    ) -> Option<ReserveProofWithAddress> {
        self.last_problem = ReserveProofProblem::MakerUnreachable;

        loop {
            self.emit(ReserveProofVerificationStatus::RequestingNewQuote {
                problem,
                attempt,
                max_attempts: MAX_NEW_QUOTES,
            });

            match self.event_loop_handle.request_quote(self.maker).await {
                Ok(quote) => return quote.reserve_proof,
                Err(err) => {
                    tracing::warn!(maker = %self.maker, attempt, error = %format!("{err:#}"), "Failed to request a new quote for its reserve proof");
                    self.wait_for_retry(NETWORK_RETRY_INTERVAL).await;
                }
            }
        }
    }

    async fn wait_for_retry(&self, duration: Duration) {
        let retry_at = SystemTime::now() + duration;
        self.emit(ReserveProofVerificationStatus::WaitingForRetry {
            problem: self.last_problem,
            retry_at_ts: retry_at
                .duration_since(UNIX_EPOCH)
                .expect("it is after 1970")
                .as_secs(),
        });

        tokio::time::sleep(duration).await;
    }

    fn emit(&self, status: ReserveProofVerificationStatus) {
        self.tauri_handle.emit_swap_progress_event(
            self.swap_id,
            TauriSwapProgressEvent::VerifyingReserveProof { status },
        );
    }
}
