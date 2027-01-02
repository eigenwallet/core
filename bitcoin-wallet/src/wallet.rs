use crate::coin_selection;
use crate::primitives::{Confirmed, EstimateFeeRate, ScriptStatus, Subscription, Watchable};
use crate::{
    BitcoinWallet, BlockHeight, PsbtPrevoutVerificationError, RpcErrorCode, VerifyPsbtPrevouts,
    bitcoin_address, parse_rpc_error_code,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use bdk_chain::spk_client::{SyncRequest, SyncRequestBuilder};
use bdk_chain::{ChainPosition, CheckPoint};
use bdk_electrum::electrum_client::{ElectrumApi, GetHistoryRes};

use bdk_wallet::KeychainKind;
use bdk_wallet::WalletPersister;
use bdk_wallet::bitcoin::FeeRate;
use bdk_wallet::bitcoin::Network;
use bdk_wallet::export::FullyNodedExport;
use bdk_wallet::rusqlite::Connection;
use bdk_wallet::template::{Bip84, DescriptorTemplate};
use bdk_wallet::{Balance, PersistedWallet};
use bitcoin::bip32::Xpriv;
use bitcoin::transaction::{InputWeightPrediction, predict_weight};
use bitcoin::{Address, Amount, Transaction, Txid, psbt::Psbt as PartiallySignedTransaction};
use bitcoin::{Psbt, ScriptBuf, Weight};
use derive_builder::Builder;
use electrum_pool::ElectrumBalancer;
use rust_decimal::Decimal;
use rust_decimal::prelude::*;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as SyncMutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;
use sync_ext::{CumulativeProgressHandle, InnerSyncCallback, SyncCallbackExt};
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::RwLock as TokioRwLock;
use tokio::sync::watch;
use tracing::{Instrument, debug_span};

pub type TauriHandle = Option<Arc<dyn BitcoinTauriHandle>>;
pub trait BitcoinTauriHandle: Send + Sync {
    /// let progress_handle = tauri_handle.new_background_process_with_initial_progress(
    ///     TauriBackgroundProgress::FullScanningBitcoinWallet,
    ///     TauriBitcoinFullScanProgress::Unknown,
    /// );
    fn start_full_scan(&self) -> Arc<dyn BitcoinTauriBackgroundTask>;

    /// let background_process_handle = self
    ///     .tauri_handle
    ///     .new_background_process_with_initial_progress(
    ///         TauriBackgroundProgress::SyncingBitcoinWallet,
    ///         TauriBitcoinSyncProgress::Unknown,
    ///     );
    fn start_sync(&self) -> Arc<dyn BitcoinTauriBackgroundTask>;
}
pub trait BitcoinTauriBackgroundTask: Send + Sync {
    /// progress_handle_clone.update(TauriBitcoinFullScanProgress::Known {
    ///     current_index: consumed,
    ///     assumed_total: total,
    /// });
    /// or
    /// background_process_handle_clone
    ///     .update(TauriBitcoinSyncProgress::Known { consumed, total });
    fn update(&self, consumed: u64, total: u64);

    /// background_process_handle.finish();
    fn finish(&self);
}

pub trait BitcoinWalletSeed {
    fn derive_extended_private_key(&self, network: bitcoin::Network) -> Result<Xpriv>;

    /// Same as `derive_extended_private_key`, but using the legacy BDK API.
    ///
    /// This is only used for the migration path from the old wallet format to the new one.
    fn derive_extended_private_key_legacy(
        &self,
        network: bdk::bitcoin::Network,
    ) -> Result<bdk::bitcoin::util::bip32::ExtendedPrivKey>;
}

/// We allow transaction fees of up to 20% of the transferred amount to ensure
/// that lock transactions can always be published, even when fees are high.
const TWENTY_PERCENT: Decimal = Decimal::from_parts(20, 0, 0, false, 2);
pub const MAX_RELATIVE_TX_FEE: Decimal = TWENTY_PERCENT;
pub const MAX_ABSOLUTE_TX_FEE: Amount = Amount::from_sat(100_000);
pub const MIN_ABSOLUTE_TX_FEE_SATS: u64 = 1000;
pub const MIN_ABSOLUTE_TX_FEE: Amount = Amount::from_sat(MIN_ABSOLUTE_TX_FEE_SATS);
pub const DUST_AMOUNT: Amount = Amount::from_sat(546);

/// Builds a transaction that spends output `vout` of `parent`.
/// The full input value pays the fee.
/// The only output contains `data` in an `OP_RETURN` script.
///
/// The signing wallet does not need to contain `parent`.
pub fn burn_output_to_op_return(
    parent: &Transaction,
    vout: u32,
    data: Vec<u8>,
) -> Result<PartiallySignedTransaction> {
    let prevout = parent
        .output
        .get(vout as usize)
        .with_context(|| format!("Transaction has no output {vout}"))?
        .clone();
    let data = bitcoin::script::PushBytesBuf::try_from(data)
        .context("OP_RETURN data is too large for a single push")?;

    let transaction = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint::new(parent.compute_txid(), vout),
            script_sig: ScriptBuf::new(),
            sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: bitcoin::Witness::new(),
        }],
        output: vec![bitcoin::TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return(&data),
        }],
    };

    let mut psbt = PartiallySignedTransaction::from_unsigned_tx(transaction)
        .context("Failed to create PSBT for the Apollo transaction")?;
    // The signing wallet has not registered `parent`, so it needs the full transaction.
    psbt.inputs[0].witness_utxo = Some(prevout);
    psbt.inputs[0].non_witness_utxo = Some(parent.clone());

    Ok(psbt)
}

/// The wallet balance, split by whether new transactions can spend it.
/// `total` is `spendable + reserved`.
#[derive(Debug, Clone, Copy)]
pub struct BalanceSplit {
    pub total: Amount,
    /// The balance without the reserved outputs.
    pub spendable: Amount,
    /// The unspent outputs that are reserved for transactions that exist already.
    /// These are the Apollo outputs of swaps with a pending Apollo transaction.
    pub reserved: Amount,
}

/// The lock transaction outputs other than the locked output.
#[derive(Debug, Clone, Copy)]
pub struct ApolloOutputShape {
    /// Size of the Apollo output script in bytes.
    pub script_size: usize,
    /// The Apollo transaction burns this value as its fee.
    pub amount: Amount,
    /// Size in bytes of the change output script. The lock transaction can have no change output.
    pub change_script_size: usize,
}

/// This is our wrapper around a bdk wallet and a corresponding
/// bdk electrum client.
/// It unifies all the functionality we need when interacting
/// with the bitcoin network.
///
/// This wallet is generic over the persister, which may be a
/// rusqlite connection, or an in-memory database, or something else.
#[derive(Clone)]
pub struct Wallet<Persister = Connection, C = Client> {
    /// The wallet, which is persisted to the disk.
    wallet: Arc<TokioMutex<PersistedWallet<Persister>>>,
    /// The database connection used to persist the wallet.
    persister: Arc<TokioMutex<Persister>>,
    /// The electrum client.
    electrum_client: Arc<C>,
    /// The cached fee estimator for the electrum client.
    cached_electrum_fee_estimator: Arc<CachedFeeEstimator<C>>,
    /// The cached fee estimator for the mempool client.
    cached_mempool_fee_estimator: Arc<Option<CachedFeeEstimator<mempool_client::MempoolClient>>>,
    /// The network this wallet is on.
    network: Network,
    /// The number of confirmations (blocks) we require for a transaction
    /// to be considered final.
    ///
    /// Usually set to 1.
    finality_confirmations: u32,
    /// We want our transactions to be confirmed after this many blocks
    /// (used for fee estimation).
    target_block: u32,
    /// The root extended private key the wallet descriptors derive from.
    xprivkey: Xpriv,
    /// The Tauri handle
    tauri_handle: TauriHandle,
    /// Outputs that no transaction built by this wallet spends. All clones share them.
    ///
    /// They belong to transactions that exist already and must stay valid, for example an Apollo transaction.
    unspendable: Arc<SyncMutex<HashSet<bitcoin::OutPoint>>>,
}

/// This is our wrapper around a bdk electrum client.
#[derive(Clone)]
pub struct Client {
    /// The underlying electrum balancer for load balancing across multiple servers.
    inner: Arc<ElectrumBalancer>,
    /// The history of transactions for each script.
    script_history: Arc<TokioRwLock<BTreeMap<ScriptBuf, Vec<GetHistoryRes>>>>,
    /// The status-update channels we poll, keyed by the watched transaction and script.
    #[allow(clippy::type_complexity)]
    subscriptions: Arc<TokioMutex<HashMap<(Txid, ScriptBuf), watch::Sender<ScriptStatus>>>>,
    /// The time of the last sync.
    last_sync: Arc<SyncMutex<Instant>>,
    /// How often we sync with the server.
    sync_interval: Duration,
    /// How long a subscription is kept alive after its last receiver is dropped.
    subscription_idle_timeout: Duration,
    /// The height of the latest block we know about.
    latest_block_height: Arc<SyncMutex<BlockHeight>>,
}

const DEFAULT_SUBSCRIPTION_IDLE_TIMEOUT: Duration = Duration::from_secs(4 * 60);

/// Holds the configuration parameters for creating a Bitcoin wallet.
/// The actual Wallet<Connection> will be constructed from this configuration.
#[derive(Builder, Clone)]
#[builder(
    name = "WalletBuilder",
    pattern = "owned",
    setter(into, strip_option),
    build_fn(
        name = "validate_config",
        private,
        error = "derive_builder::UninitializedFieldError"
    ),
    derive(Clone)
)]
pub struct WalletConfig<Seed: BitcoinWalletSeed> {
    seed: Seed,
    network: Network,
    electrum_rpc_urls: Vec<String>,
    persister: PersisterConfig,
    finality_confirmations: u32,
    target_block: u32,
    sync_interval: Duration,
    #[builder(default = "DEFAULT_SUBSCRIPTION_IDLE_TIMEOUT")]
    subscription_idle_timeout: Duration,
    #[builder(default)]
    tauri_handle: TauriHandle,
    #[builder(default = "true")]
    use_mempool_space_fee_estimation: bool,
}

impl<Seed: BitcoinWalletSeed> WalletBuilder<Seed> {
    /// Asynchronously builds the `Wallet<Connection>` using the configured parameters.
    /// This method contains the core logic for wallet initialization, including
    /// database setup, key derivation, and potential migration from older wallet formats.
    pub async fn build(self) -> Result<Wallet<Connection, Client>> {
        let config = self
            .validate_config()
            .map_err(|e| anyhow!("Builder validation failed: {e}"))?;

        let mut client = Client::new(&config.electrum_rpc_urls, config.sync_interval)
            .await
            .context("Failed to create Electrum client")?;
        client.subscription_idle_timeout = config.subscription_idle_timeout;

        match &config.persister {
            PersisterConfig::SqliteFile { data_dir } => {
                let xprivkey = config
                    .seed
                    .derive_extended_private_key(config.network)
                    .context("Failed to derive extended private key for file wallet")?;

                let wallet_parent_dir = data_dir.join(Wallet::<Connection>::WALLET_PARENT_DIR_NAME);
                let wallet_dir = wallet_parent_dir.join(Wallet::<Connection>::WALLET_DIR_NAME);
                let wallet_path = wallet_dir.join(Wallet::<Connection>::WALLET_FILE_NAME);
                let wallet_exists = wallet_path.exists();

                tokio::fs::create_dir_all(&wallet_dir)
                    .await
                    .context("Failed to create wallet directory")?;

                let open_connection = || -> Result<Connection> {
                    Connection::open(&wallet_path).context(format!(
                        "Failed to open SQLite database at {:?}",
                        wallet_path
                    ))
                };

                if wallet_exists {
                    let connection = open_connection()?;

                    Wallet::create_existing(
                        xprivkey,
                        config.network,
                        client,
                        connection,
                        config.finality_confirmations,
                        config.target_block,
                        config.tauri_handle.clone(),
                        config.use_mempool_space_fee_estimation,
                    )
                    .await
                    .context("Failed to load existing wallet")
                } else {
                    let old_wallet_export = Wallet::<Connection>::get_pre_1_0_bdk_wallet_export(
                        data_dir,
                        config.network,
                        &config.seed,
                    )
                    .await
                    .context("Failed to get pre-1.0.0 BDK wallet export for migration")?;

                    Wallet::create_new(
                        xprivkey,
                        config.network,
                        client,
                        open_connection,
                        config.finality_confirmations,
                        config.target_block,
                        old_wallet_export,
                        config.tauri_handle.clone(),
                        config.use_mempool_space_fee_estimation,
                    )
                    .await
                    .context("Failed to create new wallet")
                }
            }
            PersisterConfig::InMemorySqlite => {
                let xprivkey = config
                    .seed
                    .derive_extended_private_key(config.network)
                    .context("Failed to derive extended private key for in-memory wallet")?;

                let persister = Connection::open_in_memory()
                    .context("Failed to open in-memory SQLite database")?;

                Wallet::create_new::<Connection>(
                    xprivkey,
                    config.network,
                    client,
                    move || Ok(persister),
                    config.finality_confirmations,
                    config.target_block,
                    None,
                    config.tauri_handle.clone(),
                    config.use_mempool_space_fee_estimation,
                )
                .await
                .context("Failed to create new in-memory wallet")
            }
        }
    }
}

/// Configuration for how the wallet should be persisted.
#[derive(Debug, Clone)]
pub enum PersisterConfig {
    SqliteFile { data_dir: PathBuf },
    InMemorySqlite,
}

/// A caching wrapper around EstimateFeeRate implementations.
///
/// Uses Moka cache with TTL (Time To Live) expiration for both fee rate estimates
/// and minimum relay fees to reduce the frequency of network calls to Electrum and mempool.space APIs.
#[derive(Clone)]
pub struct CachedFeeEstimator<T> {
    inner: T,
    fee_cache: Arc<moka::future::Cache<u32, FeeRate>>,
    min_relay_cache: Arc<moka::future::Cache<(), FeeRate>>,
}

impl<T> CachedFeeEstimator<T> {
    /// Cache duration for fee estimates (2 minutes)
    const CACHE_DURATION: Duration = Duration::from_secs(120);
    /// Maximum number of cached fee rate entries (different target blocks)
    const MAX_CACHE_SIZE: u64 = 10;

    /// Create a new caching wrapper around an EstimateFeeRate implementation.
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            fee_cache: Arc::new(
                moka::future::Cache::builder()
                    .max_capacity(Self::MAX_CACHE_SIZE)
                    .time_to_live(Self::CACHE_DURATION)
                    .build(),
            ),
            min_relay_cache: Arc::new(
                moka::future::Cache::builder()
                    .max_capacity(1) // Only one min relay fee value
                    .time_to_live(Self::CACHE_DURATION)
                    .build(),
            ),
        }
    }
}

impl<T: EstimateFeeRate + Send + Sync> EstimateFeeRate for CachedFeeEstimator<T> {
    async fn estimate_feerate(&self, target_block: u32) -> Result<FeeRate> {
        // Check cache first
        if let Some(cached_rate) = self.fee_cache.get(&target_block).await {
            return Ok(cached_rate);
        }

        // If not in cache, fetch from underlying estimator
        let fee_rate = self.inner.estimate_feerate(target_block).await?;

        // Store in cache
        self.fee_cache.insert(target_block, fee_rate).await;

        Ok(fee_rate)
    }

    async fn min_relay_fee(&self) -> Result<FeeRate> {
        // Check cache first
        if let Some(cached_rate) = self.min_relay_cache.get(&()).await {
            return Ok(cached_rate);
        }

        // If not in cache, fetch from underlying estimator
        let min_relay_fee = self.inner.min_relay_fee().await?;

        // Store in cache
        self.min_relay_cache.insert((), min_relay_fee).await;

        Ok(min_relay_fee)
    }
}

impl<T> std::ops::Deref for CachedFeeEstimator<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Wallet {
    /// If this many consequent addresses are unused, we stop the full scan.
    /// On old wallets we used to generate a ton of unused addresses
    /// which results in us having a bunch of large gaps in the SPKs
    const SCAN_STOP_GAP: u32 = 500;
    /// The batch size for syncing
    const SCAN_BATCH_SIZE: u32 = 32;
    /// The number of maximum chunks to use when syncing
    const SCAN_CHUNKS: u32 = 5;

    /// Maximum time we are willing to spend retrying a wallet sync
    const SYNC_MAX_ELAPSED_TIME: Duration = Duration::from_secs(15);

    const WALLET_PARENT_DIR_NAME: &str = "wallet";
    const WALLET_DIR_NAME: &str = "wallet-post-bdk-1.0";
    const WALLET_FILE_NAME: &str = "wallet-db.sqlite";

    async fn get_pre_1_0_bdk_wallet_export(
        data_dir: impl AsRef<Path>,
        network: Network,
        seed: &impl BitcoinWalletSeed,
    ) -> Result<Option<pre_1_0_0_bdk::Export>> {
        // Construct the directory in which the old (<1.0 bdk) wallet was stored
        let wallet_parent_dir = data_dir.as_ref().join(Self::WALLET_PARENT_DIR_NAME);
        let pre_bdk_1_0_wallet_dir = wallet_parent_dir.join(pre_1_0_0_bdk::WALLET);
        let pre_bdk_1_0_wallet_exists = pre_bdk_1_0_wallet_dir.exists();

        if pre_bdk_1_0_wallet_exists {
            tracing::info!("Found old Bitcoin wallet (pre 1.0 bdk). Migrating...");

            // We need to support the legacy wallet format for the migration path.
            // We need to convert the network to the legacy BDK network type.
            let legacy_network = match network {
                Network::Bitcoin => bdk::bitcoin::Network::Bitcoin,
                Network::Testnet => bdk::bitcoin::Network::Testnet,
                _ => bail!("Unsupported network: {}", network),
            };

            let xprivkey = seed.derive_extended_private_key_legacy(legacy_network)?;
            let old_wallet =
                pre_1_0_0_bdk::OldWallet::new(&pre_bdk_1_0_wallet_dir, xprivkey, legacy_network)
                    .await?;

            let export = old_wallet.export("old-wallet").await?;

            tracing::debug!(
                external_index=%export.external_derivation_index,
                internal_index=%export.internal_derivation_index,
                "Constructed export of old Bitcoin wallet (pre 1.0 bdk) for migration"
            );

            Ok(Some(export))
        } else {
            Ok(None)
        }
    }

    /// Create a new wallet, persisted to a sqlite database.
    /// This is a private API so we allow too many arguments.
    #[allow(clippy::too_many_arguments)]
    pub async fn with_sqlite(
        seed: &impl BitcoinWalletSeed,
        network: Network,
        electrum_rpc_urls: &[String],
        data_dir: impl AsRef<Path>,
        finality_confirmations: u32,
        target_block: u32,
        sync_interval: Duration,
        env_config: swap_env::env::Config,
        tauri_handle: TauriHandle,
    ) -> Result<Wallet<bdk_wallet::rusqlite::Connection, Client>> {
        // Construct the private key, directory and wallet file for the new (>= 1.0.0) bdk wallet
        let xprivkey = seed.derive_extended_private_key(env_config.bitcoin_network)?;
        let wallet_dir = data_dir
            .as_ref()
            .join(Self::WALLET_PARENT_DIR_NAME)
            .join(Self::WALLET_DIR_NAME);
        let wallet_path = wallet_dir.join(Self::WALLET_FILE_NAME);
        let wallet_exists = wallet_path.exists();

        // Connect to the electrum server.
        let client = Client::new(electrum_rpc_urls, sync_interval).await?;

        // Make sure the wallet directory exists.
        tokio::fs::create_dir_all(&wallet_dir).await?;

        let connection =
            || Connection::open(&wallet_path).context("Failed to open SQLite database");

        // If the new Bitcoin wallet (> 1.0.0 bdk) already exists, we open it
        if wallet_exists {
            Self::create_existing(
                xprivkey,
                network,
                client,
                connection()?,
                finality_confirmations,
                target_block,
                tauri_handle,
                true, // default to true for mempool space fee estimation
            )
            .await
        } else {
            // If the new Bitcoin wallet (> 1.0.0 bdk) does not yet exist:
            // We check if we have an old (< 1.0.0 bdk) wallet. If so, we migrate.
            let export = Self::get_pre_1_0_bdk_wallet_export(data_dir, network, seed).await?;

            Self::create_new(
                xprivkey,
                network,
                client,
                connection,
                finality_confirmations,
                target_block,
                export,
                tauri_handle,
                true, // default to true for mempool space fee estimation
            )
            .await
        }
    }

    /// Create a new wallet, persisted to an in-memory sqlite database.
    /// Should only be used for testing.
    pub async fn with_sqlite_in_memory(
        seed: &impl BitcoinWalletSeed,
        network: Network,
        electrum_rpc_urls: &[String],
        finality_confirmations: u32,
        target_block: u32,
        sync_interval: Duration,
        tauri_handle: TauriHandle,
    ) -> Result<Wallet<bdk_wallet::rusqlite::Connection, Client>> {
        Self::create_new(
            seed.derive_extended_private_key(network)?,
            network,
            Client::new(electrum_rpc_urls, sync_interval)
                .await
                .expect("Failed to create electrum client"),
            || {
                bdk_wallet::rusqlite::Connection::open_in_memory()
                    .context("Failed to open in-memory SQLite database")
            },
            finality_confirmations,
            target_block,
            None,
            tauri_handle,
            true, // default to true for mempool space fee estimation
        )
        .await
    }

    /// Create a new wallet in the database and perform a full scan.
    /// This is a private API so we allow too many arguments.
    #[allow(clippy::too_many_arguments)]
    async fn create_new<Persister>(
        xprivkey: Xpriv,
        network: Network,
        client: Client,
        persister_constructor: impl FnOnce() -> Result<Persister>,
        finality_confirmations: u32,
        target_block: u32,
        old_wallet: Option<pre_1_0_0_bdk::Export>,
        tauri_handle: TauriHandle,
        use_mempool_space_fee_estimation: bool,
    ) -> Result<Wallet<Persister, Client>>
    where
        Persister: WalletPersister + Sized,
        <Persister as WalletPersister>::Error: std::error::Error + Send + Sync + 'static,
    {
        let external_descriptor = Bip84(xprivkey, KeychainKind::External)
            .build(network)
            .context("Failed to build external wallet descriptor")?;

        let internal_descriptor = Bip84(xprivkey, KeychainKind::Internal)
            .build(network)
            .context("Failed to build change wallet descriptor")?;

        // Build the wallet without a persister
        // because we create the persistence AFTER the full scan
        let mut wallet =
            bdk_wallet::Wallet::create(external_descriptor.clone(), internal_descriptor.clone())
                .network(network)
                .create_wallet_no_persist()
                .context("Failed to create persisterless wallet")?;

        // If we have an old wallet, we need to reveal the addresses that were used before
        // to speed up the initial sync.
        if let Some(old_wallet) = old_wallet {
            tracing::info!("Migrating from old Bitcoin wallet (< 1.0 bdk)");

            // We reveal the address but we DO NOT persist them yet
            // Because if we persist it'll create the wallet file and we will
            // not start the initial scan again if it's interrupted by the user
            let _ = wallet
                .reveal_addresses_to(KeychainKind::External, old_wallet.external_derivation_index);
            let _ = wallet
                .reveal_addresses_to(KeychainKind::Internal, old_wallet.internal_derivation_index);
        }

        tracing::info!("Starting initial Bitcoin wallet scan. This might take a while...");

        let progress_handle = tauri_handle.as_ref().map(|th| th.start_full_scan());

        let wallet = Arc::new(wallet);
        let ph = progress_handle.clone();
        let full_scan_response = client.inner.call("full_scan_wallet", move |electrum_client| {
            let callback = ph.clone().and_then(|ph| InnerSyncCallback::new(move |consumed, total| {
                ph.update(consumed, total);
            })).chain(InnerSyncCallback::new(move |consumed, total| {
                tracing::debug!(
                    "Full scanning Bitcoin wallet, currently at index {}. We will scan around {} in total.",
                    consumed,
                    total
                );
            }).throttle_callback(10.0)).to_full_scan_callback(Self::SCAN_STOP_GAP, 100);

            let full_scan = wallet.start_full_scan().inspect(callback);
            electrum_client.full_scan(full_scan, Self::SCAN_STOP_GAP as usize, Self::SCAN_BATCH_SIZE as usize, true)
        }).await?;

        // Only create the persister once we have the full scan result
        let mut persister = persister_constructor()?;

        // Create a new (persisted) wallet
        let mut wallet = bdk_wallet::Wallet::create(external_descriptor, internal_descriptor)
            .network(network)
            .create_wallet(&mut persister)
            .context("Failed to create wallet with persister")?;

        // Apply the full scan result to the wallet
        wallet.apply_update(full_scan_response)?;
        wallet.persist(&mut persister)?;

        if let Some(ph) = progress_handle {
            ph.finish();
        }

        tracing::trace!("Initial Bitcoin wallet scan completed");

        // Create the mempool client
        let mempool_client = if use_mempool_space_fee_estimation {
            mempool_client::MempoolClient::new(network).inspect_err(|e| {
                tracing::warn!("Failed to create mempool client: {:?}. We will only use the Electrum server for fee estimation.", e);
            }).ok()
        } else {
            None
        };

        // Create cached fee estimators
        let cached_electrum_fee_estimator = Arc::new(CachedFeeEstimator::new(client.clone()));
        let cached_mempool_fee_estimator =
            Arc::new(mempool_client.clone().map(CachedFeeEstimator::new));

        Ok(Wallet {
            wallet: wallet.into_arc_mutex_async(),
            electrum_client: Arc::new(client),
            cached_electrum_fee_estimator,
            cached_mempool_fee_estimator,
            persister: persister.into_arc_mutex_async(),
            tauri_handle,
            network,
            finality_confirmations,
            target_block,
            xprivkey,
            unspendable: Arc::default(),
        })
    }

    /// Load existing wallet data from the database
    #[allow(clippy::too_many_arguments)]
    async fn create_existing<Persister>(
        xprivkey: Xpriv,
        network: Network,
        client: Client,
        mut persister: Persister,
        finality_confirmations: u32,
        target_block: u32,
        tauri_handle: TauriHandle,
        use_mempool_space_fee_estimation: bool,
    ) -> Result<Wallet<Persister, Client>>
    where
        Persister: WalletPersister + Sized,
        <Persister as WalletPersister>::Error: std::error::Error + Send + Sync + 'static,
    {
        let external_descriptor = Bip84(xprivkey, KeychainKind::External)
            .build(network)
            .context("Failed to build external wallet descriptor")?;

        let internal_descriptor = Bip84(xprivkey, KeychainKind::Internal)
            .build(network)
            .context("Failed to build change wallet descriptor")?;

        tracing::debug!("Loading existing Bitcoin wallet from database");

        let wallet = bdk_wallet::Wallet::load()
            .descriptor(KeychainKind::External, Some(external_descriptor))
            .descriptor(KeychainKind::Internal, Some(internal_descriptor))
            .extract_keys()
            .load_wallet(&mut persister)
            .context("Failed to open database")?
            .context("No wallet found in database")?;

        // Create the mempool client with caching
        let cached_mempool_fee_estimator = if use_mempool_space_fee_estimation {
            mempool_client::MempoolClient::new(network).inspect_err(|e| {
                tracing::warn!("Failed to create mempool client: {:?}. We will only use the Electrum server for fee estimation.", e);
            }).ok().map(CachedFeeEstimator::new)
        } else {
            None
        };

        // Wrap the electrum client with caching
        let cached_electrum_fee_estimator = Arc::new(CachedFeeEstimator::new(client.clone()));

        let wallet = Wallet {
            wallet: wallet.into_arc_mutex_async(),
            electrum_client: Arc::new(client),
            cached_electrum_fee_estimator,
            cached_mempool_fee_estimator: Arc::new(cached_mempool_fee_estimator),
            persister: persister.into_arc_mutex_async(),
            tauri_handle,
            network,
            finality_confirmations,
            target_block,
            xprivkey,
            unspendable: Arc::default(),
        };

        Ok(wallet)
    }

    /// Broadcast the given transaction to the network and emit a tracing statement
    /// if done so successfully.
    ///
    /// Returns the transaction ID and a future for when the transaction meets
    /// the configured finality confirmations.
    pub async fn broadcast(
        &self,
        transaction: Transaction,
        kind: &str,
    ) -> Result<(Txid, Subscription)> {
        // to watch for confirmations, watching a single output is enough
        let subscription = self
            .subscribe_to(Box::new((
                transaction.compute_txid(),
                transaction.output[0].script_pubkey.clone(),
            )))
            .await;
        let txid = self
            .broadcast_without_subscription(transaction, kind)
            .await?;

        Ok((txid, subscription))
    }

    /// Like [`Self::broadcast`], but does not watch the transaction.
    /// Use it when the first output is not worth watching, for example an `OP_RETURN`.
    pub async fn broadcast_without_subscription(
        &self,
        transaction: Transaction,
        kind: &str,
    ) -> Result<Txid> {
        let txid = transaction.compute_txid();

        let broadcast_results = self
            .electrum_client
            .transaction_broadcast_all(&transaction)
            .await
            .with_context(|| {
                format!(
                    "Failed to broadcast Bitcoin {} transaction to any server {}",
                    kind, txid
                )
            })?;

        // Check if at least one broadcast succeeded
        let successful_count = broadcast_results.iter().filter(|r| r.is_ok()).count();
        let total_count = broadcast_results.len();

        if successful_count == 0 {
            // Collect all errors to create a MultiError
            let errors: Vec<_> = broadcast_results
                .into_iter()
                .filter_map(|result| result.err())
                .collect();

            let context = format!(
                "Bitcoin {} transaction {} failed to broadcast on all {} servers",
                kind, txid, total_count
            );

            let multi_error = electrum_pool::MultiError::new(errors, context);
            return Err(anyhow::Error::from(multi_error));
        }

        tracing::info!(
            %txid, %kind,
            successful_broadcasts = successful_count,
            total_servers = total_count,
            "Published Bitcoin transaction (accepted at {}/{} servers)",
            successful_count, total_count
        );

        self.register_unconfirmed_transaction(transaction).await?;

        Ok(txid)
    }

    /// Broadcast a transaction, but only if it's not already in the mempool/blockchain.
    /// Return txid and a subscription to it's status in either case.
    pub async fn ensure_broadcasted(
        &self,
        tx: Transaction,
        kind: &str,
    ) -> Result<(Txid, Subscription)> {
        let txid = tx.compute_txid();

        let status = self.status_of_script(&tx).await?;

        if matches!(status, ScriptStatus::InMempool | ScriptStatus::Confirmed(_)) {
            let subscription = self.subscribe_to(Box::new(tx)).await;
            return Ok((txid, subscription));
        }

        self.broadcast(tx, kind).await
    }

    pub async fn get_raw_transaction(&self, txid: Txid) -> Result<Option<Arc<Transaction>>> {
        self.get_tx(txid)
            .await
            .with_context(|| format!("Could not get raw tx with id: {}", txid))
    }

    /// Verify that every input of the PSBT references an existing unspent
    /// output (confirmed or in mempool) whose script and value match the
    /// claimed `witness_utxo`.
    pub async fn verify_psbt_prevouts(
        &self,
        psbt: &Psbt,
        cancel: &watch::Receiver<bool>,
    ) -> std::result::Result<(), PsbtPrevoutVerificationError> {
        if psbt.inputs.len() != psbt.unsigned_tx.input.len() {
            return Err(PsbtPrevoutVerificationError::InputMapCountMismatch {
                transaction_inputs: psbt.unsigned_tx.input.len(),
                input_maps: psbt.inputs.len(),
            });
        }

        let mut claims: HashMap<ScriptBuf, Vec<(bitcoin::OutPoint, Amount)>> = HashMap::new();
        for (index, (input, tx_input)) in
            psbt.inputs.iter().zip(&psbt.unsigned_tx.input).enumerate()
        {
            let Some(witness_utxo) = input.witness_utxo.as_ref() else {
                return Err(PsbtPrevoutVerificationError::MissingWitnessUtxo {
                    input_index: index,
                });
            };

            claims
                .entry(witness_utxo.script_pubkey.clone())
                .or_default()
                .push((tx_input.previous_output, witness_utxo.value));
        }

        if is_cancelled(cancel) {
            return Err(PsbtPrevoutVerificationError::Cancelled);
        }
        let (scripts, claims): (Vec<_>, Vec<_>) = claims.into_iter().unzip();
        let unspent = self.list_unspent(scripts, cancel).await?;

        for (outpoints, utxos) in claims.into_iter().zip(unspent) {
            for (outpoint, claimed_value) in outpoints {
                let Some(utxo) = utxos.iter().find(|utxo| {
                    utxo.tx_hash == outpoint.txid && utxo.tx_pos == outpoint.vout as usize
                }) else {
                    return Err(PsbtPrevoutVerificationError::PrevoutNotFound { outpoint });
                };

                let actual_value = Amount::from_sat(utxo.value);
                if actual_value != claimed_value {
                    return Err(PsbtPrevoutVerificationError::ValueMismatch {
                        outpoint,
                        actual: actual_value,
                        claimed: claimed_value,
                    });
                }
            }
        }

        Ok(())
    }

    /// Query each script separately on every server, then drain all started calls.
    /// Returned groups have the same order as `scripts`.
    ///
    /// A UTXO reported by any single server is accepted as existing; the
    /// responses of all servers are merged.
    /// Scripts are not batched: a server refusing one script (e.g. one with too
    /// many UTXOs) would fail the whole batch, and we could not tell it apart
    /// from a server problem.
    ///
    /// Once `cancel` fires, each server stops before its next script.
    async fn list_unspent(
        &self,
        scripts: Vec<ScriptBuf>,
        cancel: &watch::Receiver<bool>,
    ) -> Result<Vec<Vec<bdk_electrum::electrum_client::ListUnspentRes>>, PsbtPrevoutVerificationError>
    {
        let query_scripts = scripts.clone();
        let query_cancel = cancel.clone();
        let results = self
            .electrum_client
            .inner
            .join_quorum_and_drain("script_list_unspent", move |client| {
                query_scripts
                    .iter()
                    .map(|script| {
                        if is_cancelled(&query_cancel) {
                            return Err(bdk_electrum::electrum_client::Error::Message(
                                "Lock input check was cancelled".to_owned(),
                            ));
                        }
                        match client.inner.script_list_unspent(script) {
                            Ok(utxos) => Ok(Ok(utxos)),
                            // The server answered with an error for this script only
                            Err(bdk_electrum::electrum_client::Error::Protocol(refusal)) => {
                                Ok(Err(refusal))
                            }
                            Err(error) => Err(error),
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .context("Failed to query Electrum servers for unspent outputs")
            .map_err(PsbtPrevoutVerificationError::Electrum)?;
        if is_cancelled(cancel) {
            return Err(PsbtPrevoutVerificationError::Cancelled);
        }

        let mut answers = Vec::new();
        let mut errors = Vec::new();
        for result in results {
            match result {
                Ok(groups) => answers.push(groups),
                Err(error) => {
                    tracing::debug!(%error, "Electrum server failed to list unspent outputs");
                    errors.push(error);
                }
            }
        }
        tracing::debug!(
            scripts = scripts.len(),
            answered = answers.len(),
            failed = errors.len(),
            "Listed unspent outputs of PSBT input scripts"
        );

        if answers.is_empty() {
            return Err(PsbtPrevoutVerificationError::Electrum(
                electrum_pool::MultiError::new(
                    errors,
                    "No Electrum server returned unspent outputs for scripts".to_owned(),
                )
                .into(),
            ));
        }

        let mut per_script = vec![Vec::new(); scripts.len()];
        for groups in answers {
            for (script_answers, answer) in per_script.iter_mut().zip(groups) {
                script_answers.push(answer);
            }
        }

        scripts
            .into_iter()
            .zip(per_script)
            .map(|(script, answers)| {
                let (listed, refused): (Vec<_>, Vec<_>) =
                    answers.into_iter().partition(Result::is_ok);
                if !refused.is_empty() {
                    tracing::debug!(%script, refused = refused.len(), listed = listed.len(), "Electrum servers refused to list a script");
                }
                if listed.is_empty()
                    && let Some(Err(refusal)) = refused.into_iter().next()
                {
                    return Err(PsbtPrevoutVerificationError::ScriptRefused {
                        script,
                        refusal: refusal.to_string(),
                    });
                }
                Ok(listed.into_iter().flatten().flatten().collect())
            })
            .collect()
    }

    // Returns the TxId of the last published Bitcoin transaction
    pub async fn last_published_txid(&self) -> Result<Txid> {
        let wallet = self.wallet.lock().await;

        // Get all the transactions sorted by recency
        let mut txs = wallet.transactions().collect::<Vec<_>>();
        txs.sort_by(|tx1, tx2| tx2.chain_position.cmp(&tx1.chain_position));

        let last_tx = txs.first().context("No transactions found")?;

        Ok(last_tx.tx_node.txid)
    }

    pub async fn status_of_script(&self, tx: &dyn Watchable) -> Result<ScriptStatus> {
        self.electrum_client.status_of_script(tx, true).await
    }

    pub async fn subscribe_to(&self, tx: Box<dyn Watchable>) -> Subscription {
        let txid = tx.id();
        let script = tx.script();
        let idle_timeout = self.electrum_client.subscription_idle_timeout;

        let initial_status = match self.electrum_client.status_of_script(&tx, false).await {
            Ok(status) => Some(status),
            Err(err) => {
                tracing::debug!(%txid, %err, "Failed to get initial status for subscription. We won't notify the caller and will try again later.");
                None
            }
        };

        let mut subscriptions = self.electrum_client.subscriptions.lock().await;

        let sender = subscriptions
            .entry((txid, script.clone()))
            .or_insert_with(|| {
                let (sender, _) = watch::channel(ScriptStatus::Unseen);
                if let Some(status) = initial_status {
                    sender.send_replace(status);
                }
                let client = self.electrum_client.clone();
                let task_sender = sender.clone();

                tokio::spawn(async move {
                    let mut last_status = initial_status;
                    let mut idle_since: Option<Instant> = None;

                    loop {
                        let new_status = client
                            .status_of_script(&tx, false)
                            .await
                            .unwrap_or_else(|error| {
                                tracing::warn!(%txid, error = ?error, "Failed to get status of script");
                                ScriptStatus::Retrying
                            });

                        if new_status != ScriptStatus::Retrying {
                            last_status = Some(trace_status_change(txid, last_status, new_status));
                            let _ = task_sender.send(new_status);
                        }

                        if task_sender.receiver_count() > 0 {
                            idle_since = None;
                        } else if idle_since.get_or_insert_with(Instant::now).elapsed()
                            >= idle_timeout
                        {
                            let mut subscriptions = client.subscriptions.lock().await;

                            if subscriptions
                                .get(&(txid, script.clone()))
                                .is_some_and(|sender| sender.receiver_count() == 0)
                            {
                                tracing::debug!(%txid, ?idle_timeout, "No subscribers for transaction status, dropping subscription");
                                subscriptions.remove(&(txid, script));
                                return;
                            }

                            idle_since = None;
                        }

                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }.instrument(debug_span!("BitcoinWalletSubscription")));

                sender
            });

        Subscription {
            receiver: sender.subscribe(),
            finality_confirmations: self.finality_confirmations,
            txid,
        }
    }

    pub async fn active_subscription_count(&self) -> usize {
        self.electrum_client.subscriptions.lock().await.len()
    }

    pub async fn wallet_export(&self, role: &str) -> Result<FullyNodedExport> {
        let wallet = self.wallet.lock().await;
        match bdk_wallet::export::FullyNodedExport::export_wallet(
            &wallet,
            &format!("{}-{}", role, self.network),
            true,
        ) {
            Result::Ok(wallet_export) => Ok(wallet_export),
            Err(err_msg) => Err(anyhow::Error::msg(err_msg)),
        }
    }

    /// Get a transaction from the Electrum server or the cache.
    pub async fn get_tx(&self, txid: Txid) -> Result<Option<Arc<Transaction>>> {
        let tx = self
            .electrum_client
            .get_tx(txid)
            .await
            .context("Failed to get transaction from cache or Electrum server")?;

        Ok(tx)
    }

    /// Create a vector of sync requests
    ///
    /// This splits up all the revealed spks and builds a sync request for each chunk.
    /// Useful for syncing the whole wallet in chunks.
    async fn chunked_sync_request(
        &self,
        max_num_chunks: u32,
        batch_size: u32,
    ) -> Vec<SyncRequestBuilderFactory> {
        #[allow(clippy::type_complexity)]
        let (spks, chain_tip): (Vec<((KeychainKind, u32), ScriptBuf)>, CheckPoint) = {
            let wallet = self.wallet.lock().await;

            let spks = wallet
                .spk_index()
                .revealed_spks(..)
                .map(|(index, spk)| (index, spk.clone()))
                .collect();

            let chain_tip = wallet.local_chain().tip();

            (spks, chain_tip)
        };

        let total_spks =
            u32::try_from(spks.len()).expect("Number of SPKs should not exceed u32::MAX");

        if total_spks == 0 {
            tracing::debug!("Not syncing because there are no spks in our wallet");
            return vec![];
        }

        // We only use as many chunks as are useful to reduce the number of requests
        // given the batch size
        // This means: num_chunks * batch_size < total number of spks
        //
        // E.g we have 1000 spks and a batch size of 100, we only use 10 chunks at most
        // If we used 20 chunks we would not maximize the batch size because
        // each chunk would have 50 spks (which is less than the batch size)
        //
        // At least one chunk is always required. At most total_spks / batch_size or the provided num_chunks (whichever is smaller)
        let num_chunks = max_num_chunks.min(total_spks / batch_size).max(1);
        let chunk_size = total_spks.div_ceil(num_chunks);

        let mut chunks = Vec::new();

        for spk_chunk in spks.chunks(chunk_size as usize) {
            let factory = SyncRequestBuilderFactory {
                chain_tip: chain_tip.clone(),
                spks: spk_chunk.to_vec(),
            };
            chunks.push(factory);
        }

        chunks
    }

    /// Sync the wallet with the Blockchain
    /// Spawn `num_chunks` tasks to sync the wallet in parallel
    /// Call the callback with the cumulative progress of the sync
    pub async fn chunked_sync_with_callback(&self, callback: sync_ext::SyncCallback) -> Result<()> {
        // Construct the chunks to process
        let sync_request_factories = self
            .chunked_sync_request(Self::SCAN_CHUNKS, Self::SCAN_BATCH_SIZE)
            .await;

        tracing::debug!(
            "Starting to sync Bitcoin wallet with {} concurrent chunks and batch size of {}",
            sync_request_factories.len(),
            Self::SCAN_BATCH_SIZE
        );

        // For each sync request, store the latest progress update in a HashMap keyed by the index of the chunk
        let cumulative_progress_handle = sync_ext::CumulativeProgress::new().into_arc_mutex_sync(); // Use the newtype here

        // Assign each sync request:
        // 1. its individual callback which links back to the CumulativeProgress
        // 2. its chunk of the SyncRequest
        let sync_requests = sync_request_factories
            .into_iter()
            .enumerate()
            .map(|(index, sync_request_factory)| {
                let callback = cumulative_progress_handle
                    .clone()
                    .chunk_callback(callback.clone(), index as u64);

                (callback, sync_request_factory)
            })
            .collect::<Vec<_>>();

        // Create a vector of futures to process in parallel
        let futures = sync_requests
            .into_iter()
            .map(|(callback, sync_request_factory)| {
                self.sync_with_custom_callback(sync_request_factory, callback)
                    .in_current_span()
            });

        // Start timer to measure the time taken to sync the wallet
        let start_time = Instant::now();

        // Execute all futures concurrently and collect results
        let results = futures::future::join_all(futures).await;

        // Check if any requests failed
        for result in results {
            result?;
        }

        // Calculate the time taken to sync the wallet
        let duration = start_time.elapsed();
        tracing::trace!(
            "Synced Bitcoin wallet in {:?} with {} concurrent chunks and batch size {}",
            duration,
            Self::SCAN_CHUNKS,
            Self::SCAN_BATCH_SIZE
        );

        Ok(())
    }

    /// Sync the wallet with the blockchain, optionally calling a callback on progress updates.
    /// This will NOT emit progress events to the UI.
    ///
    /// If no sync request is provided, we default to syncing all revealed spks.
    pub async fn sync_with_custom_callback(
        &self,
        sync_request_factory: SyncRequestBuilderFactory,
        callback: InnerSyncCallback,
    ) -> Result<()> {
        let callback = Arc::new(SyncMutex::new(callback));

        let sync_response = self
            .electrum_client
            .inner
            .call("sync_wallet", move |client| {
                let sync_request_factory = sync_request_factory.clone();
                let callback = callback.clone();

                // Build the sync request
                let sync_request = sync_request_factory
                    .build()
                    .inspect(move |_, progress| {
                        if let Ok(mut guard) = callback.lock() {
                            guard.call(progress.consumed() as u64, progress.total() as u64);
                        }
                    })
                    .build();

                client.sync(sync_request, Self::SCAN_BATCH_SIZE as usize, true)
            })
            .await?;

        // We only acquire the lock after the long running .sync(...) call has finished
        let mut wallet = self.wallet.lock().await;
        wallet.apply_update(sync_response)?; // Use the full sync_response, not just chain_update

        let mut persister = self.persister.lock().await;
        wallet.persist(&mut persister)?;

        Ok(())
    }

    /// Perform a single sync of the wallet with the blockchain
    /// and emit progress events to the UI.
    async fn sync_once(&self) -> Result<()> {
        let background_process_handle = self.tauri_handle.as_ref().map(|th| th.start_sync());

        // We want to update the UI as often as possible
        let tauri_callback = background_process_handle.clone().and_then(|bph| {
            sync_ext::InnerSyncCallback::new(move |consumed, total| {
                bph.update(consumed, total);
            })
        });

        // We throttle the tracing logging to 10% increments
        let tracing_callback = sync_ext::InnerSyncCallback::new(move |consumed, total| {
            tracing::debug!("Syncing Bitcoin wallet ({}/{})", consumed, total);
        })
        .throttle_callback(10.0);

        // We chain the callbacks and then initiate the sync
        self.chunked_sync_with_callback(tauri_callback.chain(tracing_callback).finalize())
            .await?;

        if let Some(bph) = background_process_handle {
            bph.finish();
        }

        Ok(())
    }

    /// Sync the wallet with the blockchain and emit progress events to the UI.
    /// Retries the sync if it fails using an exponential backoff.
    pub async fn sync(&self) -> Result<()> {
        let backoff = backoff::ExponentialBackoffBuilder::new()
            .with_max_elapsed_time(Some(Self::SYNC_MAX_ELAPSED_TIME))
            .with_max_interval(Duration::from_secs(1))
            .build();

        backoff::future::retry_notify(
            backoff,
            || async { self.sync_once().await.map_err(backoff::Error::transient) },
            |err, wait_time: Duration| {
                tracing::warn!(
                    ?err,
                    "Failed to sync Bitcoin wallet. We will retry in {} seconds",
                    wait_time.as_secs()
                );
            },
        )
        .await
        .context("Failed to sync Bitcoin wallet after retries")
    }

    pub async fn health_check(&self) -> Result<()> {
        self.electrum_client
            .update_block_height()
            .await
            .context("Bitcoin wallet failed to reach the Electrum backend")
    }

    /// Calculate the fee for a given transaction.
    ///
    /// Will fail if the transaction inputs are not owned by this wallet.
    pub async fn transaction_fee(&self, txid: Txid) -> Result<Amount> {
        // Ensure wallet is synced before getting transaction
        self.sync().await?;

        let transaction = self
            .get_tx(txid)
            .await
            .context(
                "Could not fetch transaction from Electrum server while trying to determine fees",
            )?
            .ok_or_else(|| anyhow!("Transaction not found"))?;

        let fee = self.wallet.lock().await.calculate_fee(&transaction)?;

        Ok(fee)
    }
}

// These are the methods that are always available, regardless of the persister.
impl<T, C> Wallet<T, C> {
    /// Get the network of this wallet.
    pub fn network(&self) -> Network {
        self.network
    }

    /// Get the finality confirmations of this wallet.
    pub fn finality_confirmations(&self) -> u32 {
        self.finality_confirmations
    }

    /// Get the target block of this wallet.
    ///
    /// This is the the number of blocks we want to wait at most for
    /// one ofour transaction to be confirmed.
    pub fn target_block(&self) -> u32 {
        self.target_block
    }

    /// Insert a wallet-owned UTXO without publishing it to the backing chain.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn insert_fake_utxo(&self, amount: Amount) -> bitcoin::OutPoint {
        let mut wallet = self.wallet.lock().await;
        bdk_wallet::test_utils::receive_output_in_latest_block(&mut wallet, amount)
    }

    /// Prove control of the keys behind every input of a PSBT built by this
    /// wallet, using the BIP-32 derivation entries bdk records per input.
    pub fn prove_utxo_ownership(
        &self,
        psbt: &Psbt,
        challenge: utxo_ownership_proof::Challenge,
    ) -> Result<Vec<utxo_ownership_proof::OwnershipProof>> {
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let root_fingerprint = self.xprivkey.fingerprint(&secp);

        psbt.inputs
            .iter()
            .enumerate()
            .map(|(index, input)| {
                let (public_key, (_, path)) = input
                    .bip32_derivation
                    .iter()
                    .find(|(_, (fingerprint, _))| *fingerprint == root_fingerprint)
                    .with_context(|| {
                        format!("Input {index} has no derivation entry for our wallet root")
                    })?;

                let derived = self
                    .xprivkey
                    .derive_priv(&secp, path)
                    .with_context(|| format!("Failed to derive key for input {index}"))?;

                if derived.private_key.public_key(&secp) != *public_key {
                    bail!("Derived key for input {index} does not match its derivation entry");
                }

                Ok(utxo_ownership_proof::sign(&derived.private_key, challenge))
            })
            .collect()
    }
}

impl<Persister, C> Wallet<Persister, C>
where
    Persister: WalletPersister + Sized,
    <Persister as WalletPersister>::Error: std::error::Error + Send + Sync + 'static,
    C: EstimateFeeRate + Send + Sync + 'static,
{
    /// Returns the combined fee rate from the Electrum and Mempool clients.
    ///
    /// If the mempool client is not available, we use the Electrum client.
    /// If the mempool client is available, we use the higher of the two.
    /// If either of the clients fail but the other is successful, we use the successful one.
    /// If both clients fail, we return an error
    async fn combined_fee_rate(&self) -> Result<FeeRate> {
        self.combined_fee_rate_for_target(self.target_block).await
    }

    /// Like [`Self::combined_fee_rate`], but for a given confirmation target instead of the configured one.
    async fn combined_fee_rate_for_target(&self, target_block: u32) -> Result<FeeRate> {
        let electrum_future = self
            .cached_electrum_fee_estimator
            .estimate_feerate(target_block);
        let mempool_future = async {
            match self.cached_mempool_fee_estimator.as_ref() {
                Some(mempool_client) => mempool_client
                    .estimate_feerate(target_block)
                    .await
                    .map(Some),
                None => Ok(None),
            }
        };

        let (electrum_result, mempool_result) = tokio::join!(electrum_future, mempool_future);

        match (electrum_result, mempool_result) {
            // If both sources are successful, we use the higher one
            (Ok(electrum_rate), Ok(Some(mempool_space_rate))) => {
                tracing::debug!(
                    electrum_rate_sat_vb = electrum_rate.to_sat_per_vb_ceil(),
                    mempool_space_rate_sat_vb = mempool_space_rate.to_sat_per_vb_ceil(),
                    "Successfully fetched fee rates from both Electrum and mempool.space. We will use the higher one"
                );
                Ok(std::cmp::max(electrum_rate, mempool_space_rate))
            }
            // If the Electrum source is successful
            // but we don't have a mempool client, we use the Electrum rate
            (Ok(electrum_rate), Ok(None)) => {
                tracing::trace!(
                    electrum_rate_sat_vb = electrum_rate.to_sat_per_vb_ceil(),
                    "No mempool.space client available, using Electrum rate"
                );
                Ok(electrum_rate)
            }
            // If the Electrum source is successful
            // but the mempool source fails, we use the Electrum rate
            (Ok(electrum_rate), Err(mempool_error)) => {
                tracing::warn!(
                    ?mempool_error,
                    electrum_rate_sat_vb = electrum_rate.to_sat_per_vb_ceil(),
                    "Failed to fetch mempool.space fee rate, using Electrum rate"
                );
                Ok(electrum_rate)
            }
            // If the mempool source is successful
            // but the Electrum source fails, we use the mempool rate
            (Err(electrum_error), Ok(Some(mempool_rate))) => {
                tracing::warn!(
                    ?electrum_error,
                    mempool_rate_sat_vb = mempool_rate.to_sat_per_vb_ceil(),
                    "Electrum fee rate failed, using mempool.space rate"
                );
                Ok(mempool_rate)
            }
            // If both sources fail, we return the error
            (Err(electrum_error), Err(mempool_error)) => {
                tracing::error!(
                    ?electrum_error,
                    ?mempool_error,
                    "Failed to fetch fee rates from both Electrum and mempool.space"
                );

                Err(electrum_error)
            }
            // If the Electrum source fails and the mempool source is not available, we return the Electrum error
            (Err(electrum_error), Ok(None)) => {
                tracing::warn!(
                    ?electrum_error,
                    "Electrum failed and mempool.space client is not available"
                );
                Err(electrum_error)
            }
        }
    }

    /// Returns the minimum relay fee from the Electrum and Mempool clients.
    ///
    /// Only fails if both sources fail. Always chooses the higher value.
    async fn combined_min_relay_fee(&self) -> Result<FeeRate> {
        let electrum_future = self.cached_electrum_fee_estimator.min_relay_fee();
        let mempool_future = async {
            match self.cached_mempool_fee_estimator.as_ref() {
                Some(mempool_client) => mempool_client.min_relay_fee().await.map(Some),
                None => Ok(None),
            }
        };

        let (electrum_result, mempool_result) = tokio::join!(electrum_future, mempool_future);

        match (electrum_result, mempool_result) {
            (Ok(electrum_fee), Ok(Some(mempool_space_fee))) => {
                tracing::trace!(
                    electrum_fee = ?electrum_fee,
                    mempool_space_fee = ?mempool_space_fee,
                    "Successfully fetched min relay fee from both Electrum and mempool.space. We will use the higher value"
                );
                Ok(std::cmp::max(electrum_fee, mempool_space_fee))
            }
            (Ok(electrum_fee), Ok(None)) => {
                tracing::trace!(
                    ?electrum_fee,
                    "No mempool.space client available, using Electrum min relay fee"
                );
                Ok(electrum_fee)
            }
            (Ok(electrum_fee), Err(mempool_space_error)) => {
                tracing::warn!(
                    ?mempool_space_error,
                    ?electrum_fee,
                    "Failed to fetch mempool.space min relay fee, using Electrum min relay fee"
                );
                Ok(electrum_fee)
            }
            (Err(electrum_error), Ok(Some(mempool_space_fee))) => {
                tracing::warn!(
                    ?electrum_error,
                    ?mempool_space_fee,
                    "Failed to fetch Electrum min relay fee, using mempool.space min relay fee"
                );
                Ok(mempool_space_fee)
            }
            (Err(electrum_error), Ok(None)) => Err(electrum_error.context(
                "Failed to fetch min relay fee from Electrum, and no mempool.space client available",
            )),
            (Err(electrum_error), Err(mempool_space_error)) => Err(electrum_error
                .context(mempool_space_error)
                .context("Failed to fetch min relay fee from both Electrum and mempool.space")),
        }
    }

    /// Reserves outputs for transactions that exist already.
    /// Transactions that this wallet builds after this call never spend them.
    pub fn reserve_outpoints(&self, outpoints: impl IntoIterator<Item = bitcoin::OutPoint>) {
        self.unspendable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(outpoints);
    }

    pub fn release_outpoint(&self, outpoint: &bitcoin::OutPoint) {
        self.unspendable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(outpoint);
    }

    fn exclude_reserved_outpoints<Cs>(&self, tx_builder: &mut bdk_wallet::TxBuilder<'_, Cs>) {
        for outpoint in self
            .unspendable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            tx_builder.add_unspendable(*outpoint);
        }
    }

    pub async fn sign_and_finalize(&self, mut psbt: Psbt) -> Result<Transaction> {
        // Acquire the wallet lock once here for efficiency within the non-finalized block
        let wallet_guard = self.wallet.lock().await;

        let finalized = wallet_guard.sign(&mut psbt, Default::default())?;

        if !finalized {
            bail!("PSBT is not finalized")
        }

        // Release the lock if finalization succeeded
        drop(wallet_guard);

        let tx = psbt.extract_tx();
        Ok(tx?)
    }

    /// Returns the total Bitcoin balance, which includes pending funds
    pub async fn balance(&self) -> Result<Amount> {
        Ok(self.wallet.lock().await.balance().total())
    }

    /// Returns the balance info of the wallet, including unconfirmed funds etc.
    pub async fn balance_info(&self) -> Result<Balance> {
        Ok(self.wallet.lock().await.balance())
    }

    /// Splits the total balance into the part transactions can spend and the part
    /// reserved for transactions that were already constructed.
    ///
    /// Callers that offer to spend "all funds" must use the spendable part, because
    /// the builders never select reserved outputs.
    pub async fn balance_split(&self) -> Result<BalanceSplit> {
        let wallet = self.wallet.lock().await;
        let total = wallet.balance().total();
        let reserved_outpoints = self
            .unspendable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let reserved = wallet
            .list_unspent()
            .filter(|utxo| reserved_outpoints.contains(&utxo.outpoint))
            .map(|utxo| utxo.txout.value)
            .sum();
        let spendable = total
            .checked_sub(reserved)
            .context("Reserved outputs exceed the wallet balance")?;

        Ok(BalanceSplit {
            total,
            spendable,
            reserved,
        })
    }

    /// Reveals the next address from the wallet.
    pub async fn new_address(&self) -> Result<Address> {
        let mut wallet = self.wallet.lock().await;

        // Only reveal a new address if absolutely necessary
        // We want to avoid revealing more and more addresses
        let address = wallet.next_unused_address(KeychainKind::External).address;

        // Important: persist that we revealed a new address.
        // Otherwise the wallet might reuse it (bad).
        let mut persister = self.persister.lock().await;
        wallet.persist(&mut persister)?;

        Ok(address)
    }

    /// Builds a partially signed transaction that sends
    /// the given amount to the given address.
    /// The fee is calculated based on the weight of the transaction
    /// and the state of the current mempool.
    pub async fn send_to_address_dynamic_fee(
        &self,
        address: Address,
        amount: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<PartiallySignedTransaction> {
        // Check address and change address for network equality.
        let address = bitcoin_address::revalidate_network(address, self.network)?;

        change_override
            .as_ref()
            .map(|a| bitcoin_address::revalidate_network(a.clone(), self.network))
            .transpose()
            .context("Change address is not on the correct network")?;

        let script = address.script_pubkey();

        let psbt = {
            let mut wallet = self.wallet.lock().await;

            // Build the transaction with a dummy fee rate
            // just to figure out the final weight of the transaction
            // send_to_address(...) takes an absolute fee
            let mut tx_builder = coin_selection::build_tx(&mut wallet, max_inputs, false)?;
            self.exclude_reserved_outpoints(&mut tx_builder);

            tx_builder.add_recipient(script.clone(), amount);
            tx_builder.fee_absolute(Amount::ZERO);

            tx_builder
                .finish()
                .context("Failed to select transaction inputs")?
        };

        let weight = estimated_signed_wallet_weight(&psbt)?;
        let fee = self.estimate_fee(weight, Some(amount)).await?;

        self.send_to_address(address, amount, fee, change_override, max_inputs)
            .await
    }

    /// Builds a partially signed transaction that sweeps our entire balance
    /// to a single address.
    ///
    /// The fee is calculated based on the weight of the transaction
    /// and the state of the current mempool.
    pub async fn sweep_balance_to_address_dynamic_fee(
        &self,
        address: Address,
    ) -> Result<PartiallySignedTransaction> {
        let (max_giveable, fee) = self
            .max_giveable(address.script_pubkey().len(), None)
            .await?;

        self.send_to_address(address, max_giveable, fee, None, None)
            .await
    }

    /// Builds a partially signed transaction that sends
    /// the given amount to the given address with the given
    /// absolute fee.
    ///
    /// Ensures that the address script is at output index `0`
    /// for the partially signed transaction.
    pub async fn send_to_address(
        &self,
        address: Address,
        amount: Amount,
        spending_fee: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<PartiallySignedTransaction> {
        // Check address and change address for network equality.
        let address = bitcoin_address::revalidate_network(address, self.network)?;

        change_override
            .as_ref()
            .map(|a| bitcoin_address::revalidate_network(a.clone(), self.network))
            .transpose()
            .context("Change address is not on the correct network")?;

        let mut wallet = self.wallet.lock().await;
        let script = address.script_pubkey();

        // Build the transaction with a manual fee
        let mut tx_builder = coin_selection::build_tx(&mut wallet, max_inputs, false)?;
        self.exclude_reserved_outpoints(&mut tx_builder);
        tx_builder.add_recipient(script.clone(), amount);
        tx_builder.fee_absolute(spending_fee);

        let mut psbt = tx_builder
            .finish()
            .context("Failed to select transaction inputs")?;

        match psbt.unsigned_tx.output.as_mut_slice() {
            // our primary output is the 2nd one? reverse the vectors
            [_, second_txout] if second_txout.script_pubkey == script => {
                psbt.outputs.reverse();
                psbt.unsigned_tx.output.reverse();
            }
            [first_txout, _] if first_txout.script_pubkey == script => {
                // no need to do anything
            }
            [_] => {
                // single output, no need do anything
            }
            _ => bail!("Unexpected transaction layout"),
        }

        if let ([_, change], [_, psbt_output], Some(change_override)) = (
            &mut psbt.unsigned_tx.output.as_mut_slice(),
            &mut psbt.outputs.as_mut_slice(),
            change_override,
        ) {
            tracing::info!(change_override = ?change_override, "Overwriting change address");
            change.script_pubkey = change_override.script_pubkey();
            // Might be populated based on the previously set change address, but for the
            // overwrite we don't know unless we ask the user for more information.
            psbt_output.bip32_derivation.clear();
        }

        Ok(psbt)
    }

    /// Saves a broadcast transaction as unconfirmed, so the wallet knows it before the next sync.
    pub async fn register_unconfirmed_transaction(&self, transaction: Transaction) -> Result<()> {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time went backwards")
            .as_secs();

        {
            let mut wallet = self.wallet.lock().await;
            let mut persister = self.persister.lock().await;
            wallet.apply_unconfirmed_txs(vec![(transaction, timestamp)]);
            wallet.persist(&mut persister)?;
        }

        Ok(())
    }

    /// Builds the lock transaction.
    ///
    /// Output `0` pays `amount` to `address`. Output `1` pays `tx_apollo_fee` to `apollo_address`
    /// and funds the Apollo transaction. The change output, if any, is last.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_to_address_with_apollo_output(
        &self,
        address: Address,
        amount: Amount,
        apollo_address: Address,
        tx_apollo_fee: Amount,
        spending_fee: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<PartiallySignedTransaction> {
        let address = bitcoin_address::revalidate_network(address, self.network)?;
        let apollo_address = bitcoin_address::revalidate_network(apollo_address, self.network)?;
        let change_override = change_override
            .map(|a| bitcoin_address::revalidate_network(a, self.network))
            .transpose()
            .context("Change address is not on the correct network")?;

        let script = address.script_pubkey();
        let apollo_script = apollo_address.script_pubkey();

        let mut wallet = self.wallet.lock().await;
        let mut tx_builder = coin_selection::build_tx(&mut wallet, max_inputs, false)?;
        self.exclude_reserved_outpoints(&mut tx_builder);
        // The output order is fixed: the lock output is `0` and the Apollo output is `1`.
        tx_builder.ordering(bdk_wallet::TxOrdering::Untouched);
        tx_builder.add_recipient(script.clone(), amount);
        tx_builder.add_recipient(apollo_script.clone(), tx_apollo_fee);
        tx_builder.fee_absolute(spending_fee);

        let mut psbt = tx_builder
            .finish()
            .context("Failed to select transaction inputs")?;

        let outputs = &mut psbt.unsigned_tx.output;
        ensure!(
            matches!(outputs.len(), 2 | 3)
                && outputs[0].script_pubkey == script
                && outputs[0].value == amount
                && outputs[1].script_pubkey == apollo_script
                && outputs[1].value == tx_apollo_fee,
            "Unexpected transaction layout"
        );

        if let (Some(change), Some(change_override)) = (outputs.get_mut(2), change_override) {
            tracing::info!(change_override = ?change_override, "Overwriting change address");
            change.script_pubkey = change_override.script_pubkey();
            // The derivation path belongs to the replaced change address.
            psbt.outputs[2].bip32_derivation.clear();
        }

        Ok(psbt)
    }

    /// Whether the wallet knows the transaction, but a conflicting transaction is canonical,
    /// so the transaction cannot confirm any more.
    ///
    /// The conflicting transaction must have `min_confirmations`. BDK also prefers unconfirmed
    /// transactions by `last_seen`, so an unconfirmed or shallow replacement can still lose.
    pub async fn is_transaction_conflicted(
        &self,
        txid: Txid,
        min_confirmations: u32,
    ) -> Result<bool> {
        let wallet = self.wallet.lock().await;
        let graph = wallet.tx_graph();
        let Some(tx) = graph.get_tx(txid) else {
            return Ok(false);
        };
        if wallet.get_tx(txid).is_some() {
            return Ok(false);
        }

        let tip_height = wallet.local_chain().tip().height();
        Ok(graph
            .direct_conflicts(&tx)
            .filter_map(|(_, conflicting_txid)| wallet.get_tx(conflicting_txid))
            .any(|conflicting| match conflicting.chain_position {
                ChainPosition::Confirmed { anchor, .. } => {
                    tip_height.saturating_sub(anchor.block_id.height) + 1 >= min_confirmations
                }
                ChainPosition::Unconfirmed { .. } => false,
            }))
    }

    /// All known transactions that spend at least one output of the wallet.
    pub async fn wallet_spending_transactions(&self) -> Vec<Arc<Transaction>> {
        let wallet = self.wallet.lock().await;

        wallet
            .transactions()
            .map(|wallet_tx| wallet_tx.tx_node.tx)
            .filter(|tx| wallet.sent_and_received(tx).0 > Amount::ZERO)
            .collect()
    }

    /// Calculates the maximum "giveable" amount of this wallet.
    ///
    /// We define this as the maximum amount we can pay to a single output,
    /// already accounting for the fees we need to spend to get the
    /// transaction confirmed.
    ///
    /// With a limit, estimates a drain of the largest spendable outputs within
    /// that limit. Unselected wallet funds are excluded from the amount, not fees.
    /// Returns a tuple of (max_giveable_amount, spending_fee).
    pub async fn max_giveable(
        &self,
        locking_script_size: usize,
        max_inputs: Option<usize>,
    ) -> Result<(Amount, Amount)> {
        self.max_giveable_with_optional_apollo(locking_script_size, max_inputs, None)
            .await
    }

    /// The one path for [`BitcoinWallet::max_giveable_with_optional_apollo`] and [`Self::max_giveable`].
    ///
    /// With `apollo: None` it estimates a plain drain to one output.
    /// With `Some(shape)` it excludes `shape.amount` from the giveable amount.
    /// It then prices the fee for the Apollo output and a possible change output.
    pub async fn max_giveable_with_optional_apollo(
        &self,
        locking_script_size: usize,
        max_inputs: Option<usize>,
        apollo: Option<ApolloOutputShape>,
    ) -> Result<(Amount, Amount)> {
        let mut wallet = self.wallet.lock().await;

        // Construct a dummy drain transaction
        let dummy_script = ScriptBuf::from(vec![0u8; locking_script_size]);
        // The content differs from the drain script, so the drain output stays identifiable.
        let apollo_dummy_script = apollo.map(|shape| ScriptBuf::from(vec![1u8; shape.script_size]));
        // A drain has no change output, but the real transaction can have one.
        // Add its weight to the fee estimate.
        let change_weight = apollo
            .map(|shape| {
                bitcoin::TxOut {
                    value: Amount::ZERO,
                    script_pubkey: ScriptBuf::from(vec![0u8; shape.change_script_size]),
                }
                .weight()
            })
            .unwrap_or(Weight::ZERO);

        let mut tx_builder = coin_selection::build_tx(&mut wallet, max_inputs, true)?;
        self.exclude_reserved_outpoints(&mut tx_builder);

        tx_builder.drain_to(dummy_script.clone());
        tx_builder.fee_absolute(Amount::ZERO);
        tx_builder.drain_wallet();
        if let (Some(shape), Some(script)) = (apollo, &apollo_dummy_script) {
            tx_builder.add_recipient(script.clone(), shape.amount);
        }

        // The weight WILL NOT change, even if we change the fee
        // because we are draining the wallet (using all inputs) and
        // always have one output of constant size
        //
        // The only changeable part is the amount of the output.
        // If we increase the fee, the output amount simply will decrease
        //
        // The inputs are constant, so only the output amount changes.
        let (dummy_max_giveable, dummy_weight) = match tx_builder.finish() {
            Ok(psbt) => {
                let drain_output = psbt
                    .unsigned_tx
                    .output
                    .iter()
                    .find(|output| output.script_pubkey == dummy_script);
                let expected_outputs =
                    usize::from(apollo.is_some()) + usize::from(drain_output.is_some());
                if psbt.unsigned_tx.output.len() != expected_outputs {
                    bail!("Expected {expected_outputs} outputs in the dummy transaction");
                }

                let weight = estimated_signed_wallet_weight(&psbt)? + change_weight;
                match drain_output {
                    Some(output) => Ok((Some(output.value), weight)),
                    // With another recipient, BDK drops a drain output below dust instead of failing.
                    // Nothing is giveable then, but the fee must cover the real transaction,
                    // which has an output for the locked amount.
                    None if apollo.is_some() => {
                        let drain_weight = bitcoin::TxOut {
                            value: Amount::ZERO,
                            script_pubkey: dummy_script.clone(),
                        }
                        .weight();
                        Ok((None, weight + drain_weight))
                    }
                    None => bail!("Dummy transaction has no drain output"),
                }
            },
            Err(bdk_wallet::error::CreateTxError::CoinSelection(_)) => {
                // We don't have enough funds to create a transaction (below dust limit)
                //
                // We still want to to return a valid fee.
                // Callers of this function might want to calculate *how* large
                // the next UTXO needs to be such that we can spend any funds
                //
                // To be able to calculate an accurate fee, we need to figure out
                // the weight our drain transaction if we received another UTXO

                // We create fake deposit UTXO
                // Our dummy drain transaction will spend this deposit UTXO
                let mut fake_deposit_input = bitcoin::psbt::Input::default();

                let dummy_deposit_address = wallet.peek_address(KeychainKind::External, 0);
                let fake_deposit_script = dummy_deposit_address.script_pubkey();
                let fake_deposit_txout = bitcoin::blockdata::transaction::TxOut {
                    // The exact deposit amount does not matter
                    // because we only care about the weight of the transaction
                    // which does not depend on the amount of the input
                    value: DUST_AMOUNT * 5 + apollo.map_or(Amount::ZERO, |shape| shape.amount),
                    script_pubkey: fake_deposit_script,
                };
                let fake_deposit_tx = bitcoin::Transaction {
                    version: bitcoin::blockdata::transaction::Version::TWO,
                    lock_time: bitcoin::blockdata::locktime::absolute::LockTime::ZERO,
                    input: vec![bitcoin::TxIn {
                        previous_output: bitcoin::OutPoint::null(), // or some dummy outpoint
                        script_sig: Default::default(),
                        sequence: bitcoin::Sequence::ENABLE_RBF_NO_LOCKTIME,
                        witness: Default::default(),
                    }],
                    output: vec![fake_deposit_txout.clone()],
                };

                let fake_deposit_txid = fake_deposit_tx.compute_txid();

                fake_deposit_input.witness_utxo = Some(fake_deposit_txout);
                fake_deposit_input.non_witness_utxo = Some(fake_deposit_tx);

                // Create outpoint that points to our fake transaction's output 0
                let fake_deposit_outpoint = bitcoin::OutPoint {
                    txid: fake_deposit_txid,
                    vout: 0,
                };

                let satisfaction_weight = wallet
                    .public_descriptor(KeychainKind::External)
                    .max_weight_to_satisfy()
                    .context("Failed to compute the satisfaction weight of our descriptor")?;

                let mut tx_builder = coin_selection::build_tx(&mut wallet, max_inputs, true)?;
                self.exclude_reserved_outpoints(&mut tx_builder);

                tx_builder.drain_to(dummy_script.clone());
                tx_builder.fee_absolute(Amount::ZERO);
                tx_builder.drain_wallet();
                if let (Some(shape), Some(script)) = (apollo, &apollo_dummy_script) {
                    tx_builder.add_recipient(script.clone(), shape.amount);
                }

                tx_builder
                    .add_foreign_utxo(
                        fake_deposit_outpoint,
                        fake_deposit_input,
                        satisfaction_weight,
                    ).context("Failed to add dummy foreign utxo to calculate fee for max_giveable if we had one more utxo")?;

                // Try building the dummy drain transaction with the new fake UTXO
                // If we fail now, we propagate the error to the caller
                let psbt = tx_builder.finish()?;
                let weight = estimated_signed_wallet_weight(&psbt)? + change_weight;

                tracing::trace!(
                    weight = weight.to_wu(),
                    "Built dummy drain transaction with fake UTXO, max giveable is 0"
                );

                Ok((None, weight))
            }
            Err(e) => Err(e)
        }.context("Failed to build transaction to figure out max giveable")?;

        drop(wallet);

        // Estimate the fee rate using our real fee rate estimation
        let fee = self.estimate_fee(dummy_weight, dummy_max_giveable).await?;

        Ok(match dummy_max_giveable {
            // If the max giveable is less than the dust amount, we return 0
            Some(max_giveable) if max_giveable < DUST_AMOUNT => (Amount::ZERO, fee),
            Some(max_giveable) => {
                // If we have enough funds, we subtract the fee from the max giveable
                // and return the result
                match max_giveable.checked_sub(fee) {
                    Some(max_giveable) => (max_giveable, fee),
                    // Let's say we have 2000 sats in the wallet
                    // The dummy script chooses 0 sats as a fee
                    // and drains the 2000 sats
                    //
                    // Our smart fee estimation says we need 2500 sats to get the transaction confirmed
                    // fee = 2500
                    // dummy_max_giveable = 2000
                    // max_giveable is < 0, so we return 0 since we don't have enough funds to cover the fee
                    None => (Amount::ZERO, fee),
                }
            }
            // If we don't know the max giveable, we return 0
            // This happens if we don't have enough funds to create a transaction
            // (below dust limit)
            None => (Amount::ZERO, fee),
        })
    }

    /// Return an uncapped rate for swap setup, including the current relay minimum.
    pub async fn swap_fee_rate(&self) -> Result<FeeRate> {
        Ok(self
            .combined_fee_rate()
            .await?
            .max(self.combined_min_relay_fee().await?))
    }

    /// Estimate total tx fee for a pre-defined target block based on the
    /// transaction weight. The max fee cannot be more than MAX_PERCENTAGE_FEE
    /// of amount
    ///
    /// This uses different techniques to estimate the fee under the hood:
    /// 1. `estimate_fee_rate` from Electrum which calls `estimatesmartfee` from Bitcoin Core
    /// 2. `estimate_fee_rate_from_histogram` which calls `mempool.get_fee_histogram` from Electrum. It calculates the distance to the tip of the mempool.
    ///    it can adapt faster to sudden spikes in the mempool.
    /// 3. `MempoolClient::estimate_feerate` which uses the mempool.space API for fee estimation
    ///
    /// To compute the min relay fee we fetch from both the Electrum server and the MempoolClient.
    ///
    /// In all cases, if have multiple sources, we use the higher one.
    pub async fn estimate_fee(
        &self,
        weight: Weight,
        transfer_amount: Option<bitcoin::Amount>,
    ) -> Result<bitcoin::Amount> {
        let fee_rate = self.combined_fee_rate().await?;
        let min_relay_fee = self.combined_min_relay_fee().await?;

        estimate_fee(weight, transfer_amount, fee_rate, min_relay_fee)
    }

    /// Estimates the total fee for a transaction of the given weight to confirm within
    /// `target_block` blocks. The configured target is not used.
    pub async fn estimate_fee_for_target(
        &self,
        weight: Weight,
        target_block: u32,
    ) -> Result<bitcoin::Amount> {
        let fee_rate = self.combined_fee_rate_for_target(target_block).await?;
        let min_relay_fee = self.combined_min_relay_fee().await?;

        estimate_fee(weight, None, fee_rate, min_relay_fee)
    }
}

impl Client {
    /// Create a new client with multiple electrum servers for load balancing.
    pub async fn new(electrum_rpc_urls: &[String], sync_interval: Duration) -> Result<Self> {
        let balancer = ElectrumBalancer::new(electrum_rpc_urls.to_vec()).await?;
        let initial_last_sync = Instant::now()
            .checked_sub(sync_interval)
            .ok_or(anyhow!("failed to set last sync time"))?;

        Ok(Self {
            inner: Arc::new(balancer),
            script_history: Arc::new(TokioRwLock::new(BTreeMap::new())),
            last_sync: Arc::new(SyncMutex::new(initial_last_sync)),
            sync_interval,
            subscription_idle_timeout: DEFAULT_SUBSCRIPTION_IDLE_TIMEOUT,
            latest_block_height: Arc::new(SyncMutex::new(BlockHeight::from(0))),
            subscriptions: Arc::new(TokioMutex::new(HashMap::new())),
        })
    }

    /// Update the client state, if the refresh duration has passed.
    ///
    /// Optionally force an update even if the sync interval has not passed.
    pub async fn update_state(&self, force: bool) -> Result<()> {
        let now = Instant::now();

        if !force {
            let last_sync = *self.last_sync.lock().expect("last_sync mutex poisoned");
            if now.duration_since(last_sync) < self.sync_interval {
                return Ok(());
            }
        }

        self.update_script_histories().await?;
        self.update_block_height().await?;

        *self.last_sync.lock().expect("last_sync mutex poisoned") = Instant::now();

        Ok(())
    }

    /// Update the client state for a single script.
    ///
    /// As opposed to [`update_state`] this function does not
    /// check the time since the last update before refreshing
    /// It therefore also does not take a [`force`] parameter
    pub async fn update_state_single(&self, script: &dyn Watchable) -> Result<()> {
        self.update_script_history(script).await?;
        self.update_block_height().await?;

        Ok(())
    }

    /// Update the block height.
    ///
    /// Asks the Electrum servers in parallel and takes the highest tip,
    /// so that a server which is stuck on an old tip cannot freeze our confirmation counts.
    pub async fn update_block_height(&self) -> Result<()> {
        let results = self
            .inner
            .join_quorum("block_headers_subscribe", |client| {
                let latest_block = client.inner.block_headers_subscribe()?;

                BlockHeight::try_from(latest_block).map_err(|e| {
                    bdk_electrum::electrum_client::Error::Protocol(
                        format!("Invalid block height: {:#}", e).into(),
                    )
                })
            })
            .await
            .context("Failed to subscribe to header notifications")?;

        let mut highest_block_height = None;
        let mut errors = Vec::new();

        for result in results {
            match result {
                Ok(block_height) => {
                    highest_block_height = highest_block_height.max(Some(block_height));
                }
                Err(error) => errors.push(error),
            }
        }

        // Only if no server answered we return the errors.
        let Some(latest_block_height) = highest_block_height else {
            return Err(anyhow::Error::from(electrum_pool::MultiError::new(
                errors,
                "Failed to subscribe to header notifications",
            )));
        };

        let mut current = self
            .latest_block_height
            .lock()
            .expect("latest_block_height mutex poisoned");
        if latest_block_height > *current {
            tracing::trace!(
                block_height = u32::from(latest_block_height),
                "Got notification for new block"
            );
            *current = latest_block_height;
        }

        Ok(())
    }

    /// Update the script histories.
    async fn update_script_histories(&self) -> Result<()> {
        let scripts: Vec<_> = self.script_history.read().await.keys().cloned().collect();

        // No need to do any network request if we have nothing to fetch
        if scripts.is_empty() {
            return Ok(());
        }

        // Concurrently fetch the script histories from the electrum servers
        let results = self
            .inner
            .join_quorum("batch_script_get_history", {
                let scripts = scripts.clone();

                move |client| {
                    let script_refs: Vec<_> = scripts.iter().map(|s| s.as_script()).collect();
                    client.inner.batch_script_get_history(script_refs)
                }
            })
            .await?;

        let successful_results: Vec<Vec<Vec<GetHistoryRes>>> = results
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .cloned()
            .collect();

        // If we didn't get a single successful request, we have to fail
        if successful_results.is_empty()
            && let Some(Err(e)) = results.into_iter().find(|r| r.is_err())
        {
            return Err(e.into());
        }

        // Iterate through each script we fetched and find the highest
        // returned entry at any Electrum node
        let mut script_history = self.script_history.write().await;
        for (script_index, script) in scripts.iter().enumerate() {
            let all_history_for_script: Vec<GetHistoryRes> = successful_results
                .iter()
                .filter_map(|server_result| server_result.get(script_index))
                .flatten()
                .cloned()
                .collect();

            let mut best_history: BTreeMap<Txid, GetHistoryRes> = BTreeMap::new();
            for item in all_history_for_script {
                best_history
                    .entry(item.tx_hash)
                    .and_modify(|current| {
                        if item.height > current.height {
                            *current = item.clone();
                        }
                    })
                    .or_insert(item);
            }

            let final_history: Vec<GetHistoryRes> = best_history.into_values().collect();
            script_history.insert(script.clone(), final_history);
        }

        Ok(())
    }

    /// Update the script history of a single script.
    pub async fn update_script_history(&self, script: &dyn Watchable) -> Result<()> {
        let (script_buf, _) = script.script_and_txid();
        let script_clone = script_buf.clone();

        // Call the electrum servers in parallel to get the script history.
        let results = self
            .inner
            .join_quorum("script_get_history", move |client| {
                client.inner.script_get_history(script_clone.as_script())
            })
            .await?;

        // Collect all successful history entries from all servers.
        let mut all_history_items: Vec<GetHistoryRes> = Vec::new();
        let mut any_success = false;
        let mut first_error = None;

        for result in results {
            match result {
                Ok(history) => {
                    any_success = true;
                    all_history_items.extend(history);
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        // If any of the calls succeeded, that is fine. Only if none
        // succeeded we return the error.
        if !any_success && let Some(err) = first_error {
            return Err(err.into());
        }

        // Use a map to find the best (highest confirmation) entry for each transaction.
        let mut best_history: BTreeMap<Txid, GetHistoryRes> = BTreeMap::new();
        for item in all_history_items {
            best_history
                .entry(item.tx_hash)
                .and_modify(|current| {
                    if item.height > current.height {
                        *current = item.clone();
                    }
                })
                .or_insert(item);
        }

        let final_history: Vec<GetHistoryRes> = best_history.into_values().collect();

        self.script_history
            .write()
            .await
            .insert(script_buf, final_history);

        Ok(())
    }

    /// Broadcast a transaction to all known electrum servers in parallel.
    /// Returns the results from all servers - at least one success indicates successful broadcast.
    pub async fn transaction_broadcast_all(
        &self,
        transaction: &Transaction,
    ) -> Result<Vec<Result<bitcoin::Txid, bdk_electrum::electrum_client::Error>>> {
        // Broadcast to all electrum servers in parallel
        let results = self.inner.broadcast_all(transaction.clone()).await?;

        // Add the transaction to the cache if at least one broadcast succeeded
        if results.iter().any(|r| r.is_ok()) {
            // Note: Perhaps it is better to only populate caches of the Electrum nodes
            // that accepted our transaction?
            self.inner.populate_tx_cache(vec![transaction.clone()]);
        }

        Ok(results)
    }

    /// Get the status of a script.
    pub async fn status_of_script(
        &self,
        script: &dyn Watchable,
        force: bool,
    ) -> Result<ScriptStatus> {
        let (script_buf, txid) = script.script_and_txid();

        let is_first_time = {
            let mut history = self.script_history.write().await;
            if history.contains_key(&script_buf) {
                false
            } else {
                history.insert(script_buf.clone(), vec![]);
                true
            }
        };

        if is_first_time {
            // Immediately refetch the status of the script
            // when we first subscribe to it.
            self.update_state_single(script).await?;
        } else if force {
            // Immediately refetch the status of the script
            // when [`force`] is set to true
            self.update_state_single(script).await?;
        } else {
            // Otherwise, don't force a refetch.
            self.update_state(false).await?;
        }

        let history_guard = self.script_history.read().await;
        let history = history_guard.get(&script_buf);

        let history_of_tx: Vec<&GetHistoryRes> = history
            .into_iter()
            .flatten()
            .filter(|entry| entry.tx_hash == txid)
            .collect();

        // Destructure history_of_tx into the last entry and the rest.
        let [rest @ .., last] = history_of_tx.as_slice() else {
            // If there is no history of the transaction, it is unseen.
            return Ok(ScriptStatus::Unseen);
        };

        // There should only be one entry per txid, we will ignore the rest
        if !rest.is_empty() {
            tracing::warn!(%txid, "Found multiple history entries for the same txid. Ignoring all but the last one.");
        }

        let latest_block_height = *self
            .latest_block_height
            .lock()
            .expect("latest_block_height mutex poisoned");

        match last.height {
            // If the height is 0 or less, the transaction is still in the mempool.
            ..=0 => Ok(ScriptStatus::InMempool),
            // Otherwise, the transaction has been included in a block.
            height => Ok(ScriptStatus::Confirmed(
                Confirmed::from_inclusion_and_latest_block(
                    u32::try_from(height)?,
                    u32::from(latest_block_height),
                ),
            )),
        }
    }

    /// Get a transaction from the Electrum servers.
    ///
    /// A transaction returned by any single server is taken as proof of its
    /// existence. Concluding that a transaction does *not* exist requires
    /// `min_parallel_responses` servers to independently report it as not
    /// found — or, if fewer servers are reachable, every reachable server (at
    /// least one). If no server gives a valid answer, an error is returned.
    pub async fn get_tx(&self, txid: Txid) -> Result<Option<Arc<Transaction>>> {
        let results = self
            .inner
            .join_quorum("get_raw_transaction", move |client| {
                use bitcoin::consensus::Decodable;

                match client.inner.transaction_get_raw(&txid) {
                    Ok(raw) => {
                        let mut cursor = std::io::Cursor::new(&raw);
                        let tx =
                            bitcoin::Transaction::consensus_decode(&mut cursor).map_err(|e| {
                                bdk_electrum::electrum_client::Error::Protocol(
                                    format!("Failed to deserialize transaction: {}", e).into(),
                                )
                            })?;

                        Ok(Some(tx))
                    }
                    // A recognized "not found" is a valid answer, not a server failure
                    Err(error) if indicates_tx_not_found(&error) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .context("Failed to query Electrum servers for transaction")?;

        if let Some(tx) = results
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .filter_map(|response| response.as_ref())
            // The txid does not commit to the witness, so a server can return a different transaction. Skip it.
            .find(|tx| tx.compute_txid() == txid)
        {
            let tx = Arc::new(tx.clone());
            // Note: Perhaps it is better to only populate caches of the Electrum nodes
            // that accepted our transaction?
            self.inner.populate_tx_cache(vec![(*tx).clone()]);
            return Ok(Some(tx));
        }

        let not_found_responses = results
            .iter()
            .filter(|result| matches!(result, Ok(None)))
            .count();
        let required_not_found = self
            .inner
            .config()
            .min_parallel_responses
            .clamp(1, self.inner.client_count());

        // If the quorum was not reached, join_quorum has waited for every server,
        // so the reachable servers' answer is all the evidence there is
        let all_servers_finished = results.len() >= self.inner.client_count();

        if not_found_responses >= required_not_found
            || (all_servers_finished && not_found_responses > 0)
        {
            tracing::trace!(
                txid = %txid,
                not_found_responses,
                required_not_found,
                "Transaction reported as not found by the reachable Electrum servers"
            );
            return Ok(None);
        }

        let errors: Vec<_> = results
            .into_iter()
            .filter_map(|result| result.err())
            .collect();

        Err(anyhow::Error::from(electrum_pool::MultiError::new(
            errors,
            format!(
                "Could not determine whether transaction {} exists: only {} of the required {} servers reported it as not found",
                txid, not_found_responses, required_not_found
            ),
        )))
    }

    /// Estimate the fee rate to be included in a block at the given offset.
    /// Calls: https://electrum-protocol.readthedocs.io/en/latest/protocol-methods.html#blockchain.estimatefee
    /// Calls under the hood: https://developer.bitcoin.org/reference/rpc/estimatesmartfee.html
    ///
    /// This uses estimatesmartfee of bitcoind
    pub async fn estimate_fee_rate(&self, target_block: u32) -> Result<FeeRate> {
        // Get the fee rate in Bitcoin per kilobyte
        let btc_per_kvb = self
            .inner
            .call("estimate_fee", move |client| {
                client.inner.estimate_fee(target_block as usize)
            })
            .await?;

        // If the fee rate is less than 0, return an error
        // The Electrum server returns a value <= 0 if it cannot estimate the fee rate.
        // See: https://github.com/romanz/electrs/blob/ed0ef2ee22efb45fcf0c7f3876fd746913008de3/src/electrum.rs#L239-L245
        //      https://github.com/romanz/electrs/blob/ed0ef2ee22efb45fcf0c7f3876fd746913008de3/src/electrum.rs#L31
        if btc_per_kvb <= 0.0 {
            return Err(anyhow!(
                "Fee rate returned by Electrum server is less than 0"
            ));
        }

        // Convert to sat / kB without ever constructing an Amount from the float
        // Simply by multiplying the float with the satoshi value of 1 BTC.
        // Truncation is allowed here because we are converting to sats and rounding down sats will
        // not lose us any precision (because there is no fractional satoshi).
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let sats_per_kvb = (btc_per_kvb * Amount::ONE_BTC.to_sat() as f64).ceil() as u64;

        // Convert to sat / kwu (kwu = kB × 4)
        let sat_per_kwu = sats_per_kvb / 4;

        // Construct the fee rate
        let fee_rate = FeeRate::from_sat_per_kwu(sat_per_kwu);

        Ok(fee_rate)
    }

    /// Calculates the fee_rate needed to be included in a block at the given offset.
    /// We calculate how many vMB we are away from the tip of the mempool.
    /// This method adapts faster to sudden spikes in the mempool.
    async fn estimate_fee_rate_from_histogram(&self, target_block: u32) -> Result<FeeRate> {
        // Assume we want to get into the next block:
        // We want to be 80% of the block size away from the tip of the mempool.
        const HISTOGRAM_SAFETY_MARGIN: f32 = 0.8;

        // First we fetch the fee histogram from the Electrum server
        let fee_histogram = self
            .inner
            .call("get_fee_histogram", move |client| {
                client.inner.raw_call("mempool.get_fee_histogram", vec![])
            })
            .await?;

        // Parse the histogram as array of [fee, vsize] pairs
        let histogram: Vec<(f64, u64)> = serde_json::from_value(fee_histogram)?;

        // If the histogram is empty, we return an error
        if histogram.is_empty() {
            return Err(anyhow!(
                "The mempool seems to be empty therefore we cannot estimate the fee rate from the histogram"
            ));
        }

        // Sort the histogram by fee rate
        let mut histogram = histogram;
        histogram.sort_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        // Estimate block size (typically ~1MB = 1,000,000 vbytes)
        let estimated_block_size = 1_000_000u64;
        #[allow(clippy::cast_precision_loss)]
        let target_distance_from_tip =
            (estimated_block_size * target_block as u64) as f32 * HISTOGRAM_SAFETY_MARGIN;

        // Find cumulative vsize and corresponding fee rate
        let mut cumulative_vsize = 0u64;
        for (fee_rate, vsize) in histogram.clone() {
            cumulative_vsize += vsize;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            if cumulative_vsize >= target_distance_from_tip as u64 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let sat_per_vb = fee_rate.ceil() as u64;
                return FeeRate::from_sat_per_vb(sat_per_vb)
                    .context("Failed to create fee rate from histogram");
            }
        }

        // If we get here, the entire mempool is less than the target distance from the tip.
        // We return the lowest fee rate in the histogram.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let sat_per_vb = histogram
            .first()
            .expect("The histogram should not be empty")
            .0
            .ceil() as u64;
        FeeRate::from_sat_per_vb(sat_per_vb)
            .context("Failed to create fee rate from histogram (all mempool is less than the target distance from the tip)")
    }

    /// Get the minimum relay fee rate from the Electrum server.
    async fn min_relay_fee(&self) -> Result<FeeRate> {
        let min_relay_btc_per_kvb = self
            .inner
            .call("relay_fee", |client| client.inner.relay_fee())
            .await?;

        // Convert to sat / kB without ever constructing an Amount from the float
        // Simply by multiplying the float with the satoshi value of 1 BTC.
        // Truncation is allowed here because we are converting to sats and rounding down sats will
        // not lose us any precision (because there is no fractional satoshi).
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let sats_per_kvb = (min_relay_btc_per_kvb * Amount::ONE_BTC.to_sat() as f64).ceil() as u64;

        // Convert to sat / kwu (kwu = kB × 4)
        let sat_per_kwu = sats_per_kvb / 4;

        // Construct the fee rate
        let fee_rate = FeeRate::from_sat_per_kwu(sat_per_kwu);

        Ok(fee_rate)
    }
}

/// Whether the lock input check was cancelled, or its canceller is gone.
fn is_cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow() || cancel.has_changed().is_err()
}

/// Returns true if the error is a server response indicating that the
/// requested transaction does not exist (as opposed to the server failing
/// to answer the query).
fn indicates_tx_not_found(error: &bdk_electrum::electrum_client::Error) -> bool {
    let error_str = error.to_string();

    if error_str.contains("\"code\": Number(-5)")
        || error_str.contains("No such mempool or blockchain transaction")
        || error_str.contains("missing transaction")
    {
        return true;
    }

    let err_anyhow = anyhow!(error_str);
    matches!(
        parse_rpc_error_code(&err_anyhow),
        Ok(code) if code == i64::from(RpcErrorCode::RpcInvalidAddressOrKey)
    )
}

#[derive(Clone)]
pub struct SyncRequestBuilderFactory {
    chain_tip: bdk_wallet::chain::CheckPoint,
    spks: Vec<((KeychainKind, u32), ScriptBuf)>,
}

impl SyncRequestBuilderFactory {
    fn build(self) -> SyncRequestBuilder<(KeychainKind, u32)> {
        SyncRequest::builder()
            .chain_tip(self.chain_tip)
            .spks_with_indexes(self.spks)
    }
}

#[async_trait::async_trait]
impl VerifyPsbtPrevouts for Wallet {
    async fn verify_psbt_prevouts(
        &self,
        psbt: &Psbt,
        cancel: &watch::Receiver<bool>,
    ) -> std::result::Result<(), PsbtPrevoutVerificationError> {
        Wallet::verify_psbt_prevouts(self, psbt, cancel).await
    }
}

#[async_trait::async_trait]
impl BitcoinWallet for Wallet {
    async fn balance(&self) -> Result<Amount> {
        Wallet::balance(self).await
    }

    async fn balance_info(&self) -> Result<Balance> {
        Wallet::balance_info(self).await
    }

    async fn new_address(&self) -> Result<Address> {
        Wallet::new_address(self).await
    }

    async fn send_to_address(
        &self,
        address: Address,
        amount: Amount,
        spending_fee: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<Psbt> {
        Wallet::send_to_address(
            self,
            address,
            amount,
            spending_fee,
            change_override,
            max_inputs,
        )
        .await
    }

    async fn send_to_address_dynamic_fee(
        &self,
        address: Address,
        amount: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<Psbt> {
        Wallet::send_to_address_dynamic_fee(self, address, amount, change_override, max_inputs)
            .await
    }

    async fn send_to_address_with_apollo_output(
        &self,
        address: Address,
        amount: Amount,
        apollo_address: Address,
        tx_apollo_fee: Amount,
        spending_fee: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<Psbt> {
        Wallet::send_to_address_with_apollo_output(
            self,
            address,
            amount,
            apollo_address,
            tx_apollo_fee,
            spending_fee,
            change_override,
            max_inputs,
        )
        .await
    }

    async fn is_transaction_conflicted(&self, txid: Txid, min_confirmations: u32) -> Result<bool> {
        Wallet::is_transaction_conflicted(self, txid, min_confirmations).await
    }

    fn reserve_outpoints(&self, outpoints: Vec<bitcoin::OutPoint>) {
        Wallet::reserve_outpoints(self, outpoints)
    }

    fn release_outpoint(&self, outpoint: &bitcoin::OutPoint) {
        Wallet::release_outpoint(self, outpoint)
    }

    async fn wallet_spending_transactions(&self) -> Vec<Arc<bitcoin::Transaction>> {
        Wallet::wallet_spending_transactions(self).await
    }

    async fn sweep_balance_to_address_dynamic_fee(&self, address: Address) -> Result<Psbt> {
        Wallet::sweep_balance_to_address_dynamic_fee(self, address).await
    }

    async fn sign_and_finalize(&self, psbt: Psbt) -> Result<bitcoin::Transaction> {
        Wallet::sign_and_finalize(self, psbt).await
    }

    fn prove_utxo_ownership(
        &self,
        psbt: &Psbt,
        challenge: utxo_ownership_proof::Challenge,
    ) -> Result<Vec<utxo_ownership_proof::OwnershipProof>> {
        Wallet::prove_utxo_ownership(self, psbt, challenge)
    }

    async fn ensure_broadcasted(
        &self,
        tx: bitcoin::Transaction,
        kind: &str,
    ) -> Result<(Txid, Subscription)> {
        Wallet::ensure_broadcasted(self, tx, kind).await
    }

    async fn broadcast(
        &self,
        tx: bitcoin::Transaction,
        kind: &str,
    ) -> Result<(Txid, Subscription)> {
        Wallet::broadcast(self, tx, kind).await
    }

    async fn broadcast_without_subscription(
        &self,
        tx: bitcoin::Transaction,
        kind: &str,
    ) -> Result<Txid> {
        Wallet::broadcast_without_subscription(self, tx, kind).await
    }

    async fn sync(&self) -> Result<()> {
        Wallet::sync(self).await
    }

    async fn health_check(&self) -> Result<()> {
        Wallet::health_check(self).await
    }

    async fn subscribe_to(&self, tx: Box<dyn Watchable>) -> Subscription {
        Wallet::subscribe_to(self, tx).await
    }

    async fn status_of_script(&self, tx: &dyn Watchable) -> Result<ScriptStatus> {
        Wallet::status_of_script(self, tx).await
    }

    async fn get_raw_transaction(&self, txid: Txid) -> Result<Option<std::sync::Arc<Transaction>>> {
        Wallet::get_raw_transaction(self, txid).await
    }

    async fn max_giveable_with_optional_apollo(
        &self,
        locking_script_size: usize,
        max_inputs: Option<usize>,
        apollo: Option<ApolloOutputShape>,
    ) -> Result<(Amount, Amount)> {
        Wallet::max_giveable_with_optional_apollo(self, locking_script_size, max_inputs, apollo)
            .await
    }

    async fn estimate_fee(
        &self,
        weight: Weight,
        transfer_amount: Option<Amount>,
    ) -> Result<Amount> {
        Wallet::estimate_fee(self, weight, transfer_amount).await
    }

    async fn estimate_fee_for_target(&self, weight: Weight, target_block: u32) -> Result<Amount> {
        Wallet::estimate_fee_for_target(self, weight, target_block).await
    }

    async fn swap_fee_rate(&self) -> Result<FeeRate> {
        Wallet::swap_fee_rate(self).await
    }

    fn network(&self) -> Network {
        self.network
    }

    fn finality_confirmations(&self) -> u32 {
        self.finality_confirmations
    }

    async fn wallet_export(&self, role: &str) -> Result<FullyNodedExport> {
        Wallet::wallet_export(self, role).await
    }
}

impl EstimateFeeRate for Client {
    async fn estimate_feerate(&self, target_block: u32) -> Result<FeeRate> {
        // Now that the Electrum client methods are async, we can parallelize the calls
        let (electrum_conservative_fee_rate, electrum_histogram_fee_rate) = tokio::join!(
            self.estimate_fee_rate(target_block),
            self.estimate_fee_rate_from_histogram(target_block)
        );

        match (electrum_conservative_fee_rate, electrum_histogram_fee_rate) {
            // If both the histogram and conservative fee rate are successful, we use the higher one
            (Ok(electrum_conservative_fee_rate), Ok(electrum_histogram_fee_rate)) => {
                tracing::debug!(
                    electrum_conservative_fee_rate_sat_vb =
                        electrum_conservative_fee_rate.to_sat_per_vb_ceil(),
                    electrum_histogram_fee_rate_sat_vb =
                        electrum_histogram_fee_rate.to_sat_per_vb_ceil(),
                    "Successfully fetched fee rates from both sources. We will use the higher one"
                );

                Ok(electrum_conservative_fee_rate.max(electrum_histogram_fee_rate))
            }
            // If the conservative fee rate fails, we use the histogram fee rate
            (Err(electrum_conservative_fee_rate_error), Ok(electrum_histogram_fee_rate)) => {
                tracing::warn!(
                    electrum_conservative_fee_rate_error = ?electrum_conservative_fee_rate_error,
                    electrum_histogram_fee_rate_sat_vb = electrum_histogram_fee_rate.to_sat_per_vb_ceil(),
                    "Failed to fetch conservative fee rate, using histogram fee rate"
                );
                Ok(electrum_histogram_fee_rate)
            }
            // If the histogram fee rate fails, we use the conservative fee rate
            (Ok(electrum_conservative_fee_rate), Err(electrum_histogram_fee_rate_error)) => {
                tracing::warn!(
                    electrum_histogram_fee_rate_error = ?electrum_histogram_fee_rate_error,
                    electrum_conservative_fee_rate_sat_vb = electrum_conservative_fee_rate.to_sat_per_vb_ceil(),
                    "Failed to fetch histogram fee rate, using conservative fee rate"
                );
                Ok(electrum_conservative_fee_rate)
            }
            // If both the histogram and conservative fee rate fail, we return an error
            (Err(electrum_conservative_fee_rate_error), Err(electrum_histogram_fee_rate_error)) => {
                Err(electrum_conservative_fee_rate_error
                    .context(electrum_histogram_fee_rate_error)
                    .context("Failed to fetch both the conservative and histogram fee rates from Electrum"))
            }
        }
    }

    async fn min_relay_fee(&self) -> Result<FeeRate> {
        Client::min_relay_fee(self).await
    }
}

/// Extension trait for our custom concurrent sync implementation.
mod sync_ext {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex as SyncMutex;

    use bdk_wallet::KeychainKind;

    use super::IntoArcMutex;

    /// Type alias for an optional callback
    /// that is used to report progress of a sync (or a chunk of a sync)
    pub type InnerSyncCallback = Option<Box<dyn FnMut(u64, u64) + Send + 'static>>;

    /// Type alias for the thread-safe, reference-counted callback of an [`InnerSyncCallback`]
    pub type SyncCallback = Arc<SyncMutex<InnerSyncCallback>>;

    pub trait SyncCallbackExt {
        #[allow(clippy::new_ret_no_self)]
        fn new<F>(callback: F) -> InnerSyncCallback
        where
            F: FnMut(u64, u64) + Send + 'static;
        fn throttle_callback(self, min_percentage_increase: f32) -> InnerSyncCallback;
        fn chain(self, callback: InnerSyncCallback) -> InnerSyncCallback;
        fn finalize(self) -> SyncCallback;
        fn call(&mut self, consumed: u64, total: u64);
        #[allow(clippy::type_complexity)]
        fn to_full_scan_callback(
            self,
            stop_gap: u32,
            assumed_buffer: u32,
        ) -> Box<dyn FnMut(KeychainKind, u32, &bitcoin::Script) + Send + 'static>
        where
            Self: Sized;
    }

    impl SyncCallbackExt for InnerSyncCallback {
        /// Creates a new sync callback from a callback function.
        fn new<F>(callback: F) -> InnerSyncCallback
        where
            F: FnMut(u64, u64) + Send + 'static,
        {
            Some(Box::new(callback))
        }

        /// Throttles a sync callback, invoking the original callback only when
        /// the progress has increased by at least `min_percentage_increase` since the last invocation.
        ///
        /// Ensures the callback is always invoked when progress reaches 100%.
        fn throttle_callback(self, min_percentage_increase: f32) -> InnerSyncCallback {
            let mut callback = self?;

            let mut last_reported_percentage: f64 = 0.0;
            let threshold = min_percentage_increase as f64 / 100.0;
            let threshold = threshold.clamp(0.0, 1.0);

            #[allow(clippy::cast_precision_loss)]
            Some(Box::new(move |consumed, total| {
                if total == 0 {
                    return;
                }

                let current_percentage = consumed as f64 / total as f64;
                let is_complete = consumed == total;
                let should_report = is_complete
                    || (current_percentage - last_reported_percentage >= threshold)
                    || last_reported_percentage == 0.0;

                if should_report {
                    callback(consumed, total);
                    last_reported_percentage = current_percentage;
                }
            }))
        }

        /// Chains this callback with another callback
        /// Creates a new callback that invokes both callbacks in order.
        fn chain(mut self, mut callback: InnerSyncCallback) -> InnerSyncCallback {
            Self::new(move |consumed, total| {
                self.call(consumed, total);
                callback.call(consumed, total);
            })
        }

        /// Calls the callback with the given progress, if it's Some(...).
        fn call(&mut self, consumed: u64, total: u64) {
            if let Some(cb) = self.as_mut() {
                cb(consumed, total);
            }
        }

        /// Builds a Arc<Mutex<Self>> from the callback
        fn finalize(self) -> SyncCallback {
            self.into_arc_mutex_sync()
        }

        fn to_full_scan_callback(
            mut self,
            stop_gap: u32,
            assumed_buffer: u32,
        ) -> Box<dyn FnMut(KeychainKind, u32, &bitcoin::Script) + Send + 'static>
        where
            Self: Sized,
        {
            Box::new(move |_, current_index, _| {
                let total = stop_gap.max(current_index + assumed_buffer);

                self.call(current_index as u64, total as u64);
            })
        }
    }

    // This struct combines progress updates from different chunks
    // and makes them seem like a single progress update to outsiders
    pub struct CumulativeProgress(HashMap<u64, (u64, u64)>);

    impl CumulativeProgress {
        pub fn new() -> Self {
            Self(HashMap::new())
        }

        /// Get the cumulative progress from all cached singular progress updates
        pub fn get_cumulative(&self) -> (u64, u64) {
            let total_consumed = self.0.values().map(|(consumed, _)| *consumed).sum();
            let total_total = self.0.values().map(|(_, total)| *total).sum();

            (total_consumed, total_total)
        }

        /// Updates the progress of a single chunk
        pub fn insert_single(&mut self, index: u64, consumed: u64, total: u64) {
            self.0.insert(index, (consumed, total));
        }
    }

    pub trait CumulativeProgressHandle {
        fn chunk_callback(self, callback: SyncCallback, index: u64) -> InnerSyncCallback;
    }

    impl CumulativeProgressHandle for Arc<SyncMutex<CumulativeProgress>> {
        /// Takes a callback function and an index of singular SyncRequest chunk
        ///
        /// Returns a new SyncCallback that when called will update the cumulative progress
        ///
        /// The given callback will be called when there's a progress update for the given chunk
        ///
        /// If one wants to a callback to be called called for every update you need to
        /// pass it into every call to this function for every chunk.
        fn chunk_callback(self, callback: SyncCallback, index: u64) -> InnerSyncCallback {
            InnerSyncCallback::new(move |consumed, total| {
                // Insert the latest progress update into the cache
                if let Ok(mut cache) = self.lock() {
                    cache.insert_single(index, consumed, total);

                    // Calculate the cumulative consumed and the cumulative total
                    let (cumulative_consumed, cumulative_total) = cache.get_cumulative();

                    // Send the cumulative progress to the callback
                    // We use sync Mutex here but it's ok because we're only blocking for a short time
                    let callback = callback.lock();
                    if let Ok(mut callback) = callback {
                        callback.call(cumulative_consumed, cumulative_total);
                    }
                }
            })
        }
    }
}

pub fn trace_status_change(
    txid: Txid,
    old: Option<ScriptStatus>,
    new: ScriptStatus,
) -> ScriptStatus {
    match (old, new) {
        (None, new_status) => {
            tracing::debug!(%txid, status = %new_status, "Found relevant Bitcoin transaction");
        }
        (Some(old_status), new_status) if old_status != new_status => {
            tracing::trace!(%txid, %new_status, %old_status, "Bitcoin transaction status changed");
        }
        _ => {}
    }

    new
}

/// Upper bound on the weight of `tx` once signed, rounded up to whole virtual
/// bytes. Assumes every input spends a P2WPKH output and is signed with a
/// maximum-size signature.
pub fn estimated_signed_p2wpkh_weight(tx: &Transaction) -> Weight {
    let weight = predict_weight(
        tx.input.iter().map(|_| InputWeightPrediction::P2WPKH_MAX),
        tx.script_pubkey_lens(),
    );
    Weight::from_vb_unchecked(weight.to_vbytes_ceil())
}

/// Weight of a transaction built by our wallet once we sign every input.
fn estimated_signed_wallet_weight(psbt: &Psbt) -> Result<Weight> {
    for input in &psbt.inputs {
        let utxo = input
            .witness_utxo
            .as_ref()
            .context("Wallet transaction input has no witness UTXO")?;
        anyhow::ensure!(
            utxo.script_pubkey.is_p2wpkh(),
            "Wallet transaction input does not spend a P2WPKH output"
        );
    }
    Ok(estimated_signed_p2wpkh_weight(&psbt.unsigned_tx))
}

/// Estimate the absolute fee for a transaction.
///
/// This function takes the following parameters:
/// - `weight`: The weight of the transaction
/// - `transfer_amount`: The amount of the transfer. Can be `None` if we don't know the transfer amount yet.
///    If the transfer amount is `None`, we will not check the relative fee bound.
/// - `fee_rate_estimation`: The fee rate provided by the user (from fee estimation source)
/// - `min_relay_fee_rate`: The minimum relay fee rate (from fee estimation source, might vary depending on mempool congestion)
///
/// This function will fail if:
/// - The transfer amount is less than the dust amount
/// - The fee rate / min relay fee rate provided by the user is greater than 100M sat/vbyte (sanity check)
///
/// This functions ensures:
/// - We never spend more than MAX_RELATIVE_TX_FEE of the transfer amount on fees
/// - We never use a fee rate higher than MAX_TX_FEE_RATE (100M sat/vbyte)
/// - We never go below 1000 sats (absolute minimum relay fee)
/// - We never go below the minimum relay fee rate (from the fee estimation source)
///
/// We also add a constant safety margin to the fee
pub fn estimate_fee(
    weight: Weight,
    transfer_amount: Option<Amount>,
    fee_rate_estimation: FeeRate,
    min_relay_fee_rate: FeeRate,
) -> Result<Amount> {
    if let Some(transfer_amount) = transfer_amount {
        // We cannot transfer less than the dust amount
        if transfer_amount <= DUST_AMOUNT {
            bail!(
                "Transfer amount needs to be greater than Bitcoin dust amount. Got: {} sats",
                transfer_amount.to_sat()
            );
        }
    }

    // Sanity checks
    if fee_rate_estimation.to_sat_per_vb_ceil() > 100_000_000
        || min_relay_fee_rate.to_sat_per_vb_ceil() > 100_000_000
    {
        bail!("A fee_rate or min_relay_fee of > 1BTC does not make sense")
    }

    // Choose the highest fee rate of:
    // 1. The fee rate provided by the user (comes from fee estimation source)
    // 2. The minimum relay fee rate (comes from fee estimation source, might vary depending on mempool congestion)
    // 3. The broadcast minimum fee rate (hardcoded in the Bitcoin library)
    // We round up to the next sat/vbyte
    let recommended_fee_rate = FeeRate::from_sat_per_vb(
        fee_rate_estimation
            .to_sat_per_vb_ceil()
            .max(min_relay_fee_rate.to_sat_per_vb_ceil())
            .max(FeeRate::BROADCAST_MIN.to_sat_per_vb_ceil()),
    )
    .context("Failed to compute recommended fee rate")?;

    if recommended_fee_rate > fee_rate_estimation {
        tracing::warn!(
            "Estimated fee was below the minimum relay fee rate. Falling back to: {} sats/vbyte",
            recommended_fee_rate.to_sat_per_vb_ceil()
        );
    }

    // Compute the absolute fee in satoshis for the given weight
    let recommended_fee_absolute_sats = recommended_fee_rate
        .checked_mul_by_weight(weight)
        .context("Failed to compute recommended fee rate")?;

    tracing::debug!(
        ?transfer_amount,
        %weight,
        %fee_rate_estimation,
        recommended_fee_rate = %recommended_fee_rate.to_sat_per_vb_ceil(),
        %recommended_fee_absolute_sats,
        "Estimated fee for transaction",
    );

    // If the recommended fee is above the absolute max allowed fee, we fall back to the absolute max allowed fee
    //
    // We only care about this if the transfer amount is known
    if let Some(transfer_amount) = transfer_amount {
        // We never want to spend more than specific percentage of the transfer amount
        // on fees
        let absolute_max_allowed_fee = Amount::from_sat(
            MAX_RELATIVE_TX_FEE
                .saturating_mul(Decimal::from(transfer_amount.to_sat()))
                .ceil()
                .to_u64()
                .expect("Max relative tx fee to fit into u64"),
        );

        if recommended_fee_absolute_sats > absolute_max_allowed_fee {
            let max_relative_tx_fee_percentage = MAX_RELATIVE_TX_FEE
                .saturating_mul(Decimal::from(100))
                .ceil()
                .to_u64()
                .expect("Max relative tx fee to fit into u64");

            tracing::warn!(
                "Relative bound of transaction fees reached. We don't want to spend more than {}% of our transfer amount on fees. Falling back to: {} sats",
                max_relative_tx_fee_percentage,
                absolute_max_allowed_fee.to_sat()
            );

            return Ok(absolute_max_allowed_fee);
        }
    }

    // Bitcoin Core has a minimum relay fee of 1000 sats, regardless of the transaction size
    // Essentially this is an extension of the minimum relay fee rate
    // but some nodes ceil the transaction size to 1000 vbytes
    if recommended_fee_absolute_sats < MIN_ABSOLUTE_TX_FEE {
        tracing::warn!(
            "Recommended fee rate is below the absolute minimum relay fee. Falling back to: {} sats",
            MIN_ABSOLUTE_TX_FEE.to_sat()
        );

        return Ok(MIN_ABSOLUTE_TX_FEE);
    }

    // We have a hard limit of 100M sats on the absolute fee
    if recommended_fee_absolute_sats > MAX_ABSOLUTE_TX_FEE {
        tracing::warn!(
            "Hard bound of transaction fee reached. Falling back to: {} sats",
            MAX_ABSOLUTE_TX_FEE.to_sat()
        );

        return Ok(MAX_ABSOLUTE_TX_FEE);
    }

    // Return the recommended fee without any safety margin
    Ok(recommended_fee_absolute_sats)
}

mod mempool_client {
    static HTTP_TIMEOUT: Duration = Duration::from_secs(15);
    static BASE_URL: &str = "https://mempool.space";

    use super::EstimateFeeRate;
    use anyhow::{Context, Result, bail};
    use bitcoin::{FeeRate, Network};
    use serde::Deserialize;
    use std::time::Duration;

    /// A client for the mempool.space API.
    ///
    /// This client is used to estimate the fee rate for a transaction.
    #[derive(Clone)]
    pub struct MempoolClient {
        client: reqwest::Client,
        base_url: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MempoolFees {
        fastest_fee: u64,
        half_hour_fee: u64,
        hour_fee: u64,
        minimum_fee: u64,
    }

    impl MempoolClient {
        pub fn new(network: Network) -> Result<Self> {
            let base_url = match network {
                Network::Bitcoin => BASE_URL.to_string(),
                Network::Testnet => format!("{}/testnet", BASE_URL),
                Network::Signet => format!("{}/signet", BASE_URL),
                _ => bail!("mempool.space fee estimation unsupported for network"),
            };

            let client = reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .build()
                .context("Failed to build mempool.space HTTP client")?;

            Ok(MempoolClient { client, base_url })
        }

        /// Fetch the fees (`fees/recommended` endpoint) from the mempool.space API
        async fn fetch_fees(&self) -> Result<MempoolFees> {
            let url = format!("{}/api/v1/fees/recommended", self.base_url);

            let response = self.client.get(url).send().await?;

            let fees: MempoolFees = response.json().await?;

            Ok(fees)
        }
    }

    impl EstimateFeeRate for MempoolClient {
        async fn estimate_feerate(&self, target_block: u32) -> Result<FeeRate> {
            let fees = self.fetch_fees().await?;

            // Match the target block to the correct fee rate
            let sat_per_vb = match target_block {
                0..=2 => fees.fastest_fee,
                3 => fees.half_hour_fee,
                _ => fees.hour_fee,
            };

            // Construct the fee rate
            FeeRate::from_sat_per_vb(sat_per_vb)
                .context("Failed to parse mempool fee rate (out of range)")
        }

        async fn min_relay_fee(&self) -> Result<FeeRate> {
            let fees = self.fetch_fees().await?;

            // Match the target block to the correct fee rate
            let minimum_relay_fee = fees.minimum_fee;

            // Construct the fee rate
            FeeRate::from_sat_per_vb(minimum_relay_fee)
                .context("Failed to parse mempool min relay fee (out of range)")
        }
    }
}

pub mod pre_1_0_0_bdk {
    //! This module contains some code for creating a bdk wallet from before the update.
    //! We need to keep this around to be able to migrate the wallet.

    use std::path::Path;
    use std::sync::Arc;

    use anyhow::{Result, anyhow};
    use bdk::KeychainKind;
    use bdk::bitcoin::Network;
    use bdk::bitcoin::util::bip32::ExtendedPrivKey;
    use bdk::sled::Tree;
    use tokio::sync::Mutex as TokioMutex;

    use super::IntoArcMutex;

    pub const WALLET: &str = "wallet";
    const SLED_TREE_NAME: &str = "default_tree";

    /// The is the old bdk wallet before the migration.
    /// We need to construct it before migration to get the keys and revelation indices.
    pub struct OldWallet<D = Tree> {
        wallet: Arc<TokioMutex<bdk::Wallet<D>>>,
        network: Network,
    }

    /// This is all the data we need from the old wallet to be able to migrate it
    /// and check whether we did it correctly.
    pub struct Export {
        /// Wallet descriptor and blockheight.
        pub export: bdk_wallet::export::FullyNodedExport,
        /// Index of the last external address that was revealed.
        pub external_derivation_index: u32,
        /// Index of the last internal address that was revealed.
        pub internal_derivation_index: u32,
    }

    impl OldWallet {
        /// Create a new old wallet.
        pub async fn new(
            data_dir: impl AsRef<Path>,
            xprivkey: ExtendedPrivKey,
            network: Network,
        ) -> Result<Self> {
            let data_dir = data_dir.as_ref();
            let wallet_dir = data_dir.join(WALLET);
            let database = bdk::sled::open(wallet_dir)?.open_tree(SLED_TREE_NAME)?;

            let wallet = bdk::Wallet::new(
                bdk::template::Bip84(xprivkey, KeychainKind::External),
                Some(bdk::template::Bip84(xprivkey, KeychainKind::Internal)),
                network,
                database,
            )?;

            Ok(Self {
                wallet: wallet.into_arc_mutex_async(),
                network,
            })
        }

        /// Get a full export of the wallet including descriptors and blockheight.
        /// It also includes the internal (change) address and external (receiving) address derivation indices.
        pub async fn export(&self, role: &str) -> Result<Export> {
            let wallet = self.wallet.lock().await;
            let export = bdk::wallet::export::FullyNodedExport::export_wallet(
                &wallet,
                &format!("{}-{}", role, self.network),
                true,
            )
            .map_err(|_| anyhow!("Failed to export old wallet descriptor"))?;

            // Because we upgraded bdk, the type id changed.
            // Thus, we serialize to json and then deserialize to the new type.
            let json = serde_json::to_string(&export)?;
            let export = serde_json::from_str::<bdk_wallet::export::FullyNodedExport>(&json)?;

            let external_info = wallet.get_address(bdk::wallet::AddressIndex::LastUnused)?;
            let external_derivation_index = external_info.index;

            let internal_info =
                wallet.get_internal_address(bdk::wallet::AddressIndex::LastUnused)?;
            let internal_derivation_index = internal_info.index;

            Ok(Export {
                export,
                internal_derivation_index,
                external_derivation_index,
            })
        }
    }
}

/// Trait for converting a type into an Arc<Mutex<T>>.
// We use this a ton in this file so this is a convenience trait.
trait IntoArcMutex<T> {
    fn into_arc_mutex_async(self) -> Arc<TokioMutex<T>>;
    fn into_arc_mutex_sync(self) -> Arc<SyncMutex<T>>;
}

impl<T> IntoArcMutex<T> for T {
    fn into_arc_mutex_async(self) -> Arc<TokioMutex<T>> {
        Arc::new(TokioMutex::new(self))
    }

    fn into_arc_mutex_sync(self) -> Arc<SyncMutex<T>> {
        Arc::new(SyncMutex::new(self))
    }
}

/// For tests
#[derive(Clone)]
pub struct StaticFeeRate {
    fee_rate: FeeRate,
    min_relay_fee: bitcoin::Amount,
}

impl StaticFeeRate {
    pub fn new(fee_rate: FeeRate, min_relay_fee: bitcoin::Amount) -> Self {
        Self {
            fee_rate,
            min_relay_fee,
        }
    }
}

impl EstimateFeeRate for StaticFeeRate {
    async fn estimate_feerate(&self, _target_block: u32) -> Result<FeeRate> {
        Ok(self.fee_rate)
    }

    async fn min_relay_fee(&self) -> Result<FeeRate> {
        Ok(FeeRate::from_sat_per_vb(self.min_relay_fee.to_sat()).unwrap())
    }
}

#[derive(Debug)]
pub struct TestWalletBuilder {
    utxo_amount: u64,
    sats_per_vb: u64,
    min_relay_sats_per_vb: u64,
    key: bitcoin::bip32::Xpriv,
    num_utxos: u8,
}

impl TestWalletBuilder {
    /// Creates a new, funded wallet with sane default fees.
    ///
    /// Unless you are testing things related to fees, this is likely what you
    /// want.
    pub fn new(amount: u64) -> Self {
        TestWalletBuilder {
            utxo_amount: amount,
            sats_per_vb: 1,
            min_relay_sats_per_vb: 1,
            key: "tprv8ZgxMBicQKsPeZRHk4rTG6orPS2CRNFX3njhUXx5vj9qGog5ZMH4uGReDWN5kCkY3jmWEtWause41CDvBRXD1shKknAMKxT99o9qUTRVC6m".parse().unwrap(),
            num_utxos: 1,
        }
    }

    pub fn with_zero_fees(self) -> Self {
        Self {
            sats_per_vb: 0,
            min_relay_sats_per_vb: 0,
            ..self
        }
    }

    pub fn with_fees(self, sats_per_vb: u64, min_relay_sats_per_vb: u64) -> Self {
        Self {
            sats_per_vb,
            min_relay_sats_per_vb,
            ..self
        }
    }

    pub fn with_key(self, key: bitcoin::bip32::Xpriv) -> Self {
        Self { key, ..self }
    }

    pub fn with_num_utxos(self, number: u8) -> Self {
        Self {
            num_utxos: number,
            ..self
        }
    }

    pub async fn build(self) -> Wallet<Connection, StaticFeeRate> {
        use bdk_wallet::chain::BlockId;
        use bdk_wallet::test_utils::{insert_checkpoint, receive_output_in_latest_block};

        let bdk_network = bitcoin::Network::Regtest;

        let external_descriptor = Bip84(self.key, KeychainKind::External)
            .build(bdk_network)
            .expect("Failed to build external descriptor for test wallet");
        let internal_descriptor = Bip84(self.key, KeychainKind::Internal)
            .build(bdk_network)
            .expect("Failed to build internal descriptor for test wallet");

        let mut persister = bdk_wallet::rusqlite::Connection::open_in_memory()
            .expect("Failed to open in-memory DB for test wallet");

        let bdk_core_wallet = bdk_wallet::Wallet::create(external_descriptor, internal_descriptor)
            .network(bdk_network)
            .create_wallet(&mut persister)
            .expect("Failed to create bdk_wallet::Wallet for test");

        let client = StaticFeeRate::new(
            FeeRate::from_sat_per_vb(self.sats_per_vb).unwrap(),
            bitcoin::Amount::from_sat(self.min_relay_sats_per_vb),
        );

        let cached_electrum_fee_estimator = Arc::new(CachedFeeEstimator::new(client.clone()));

        let wallet = Wallet {
            wallet: bdk_core_wallet.into_arc_mutex_async(),
            electrum_client: Arc::new(client),
            cached_electrum_fee_estimator,
            cached_mempool_fee_estimator: Arc::new(None), // We don't use mempool client in tests
            persister: persister.into_arc_mutex_async(),
            tauri_handle: None,
            network: Network::Regtest,
            finality_confirmations: 1,
            target_block: 1,
            xprivkey: self.key,
            unspendable: Arc::default(),
        };

        let mut locked_wallet = wallet.wallet.try_lock().unwrap();

        // Create a block
        insert_checkpoint(
            &mut locked_wallet,
            BlockId {
                height: 42,
                hash: <bitcoin::blockdata::block::BlockHash as bitcoin::hashes::Hash>::all_zeros(),
            },
        );

        // Fund the wallet with fake utxos
        for _ in 0..self.num_utxos {
            receive_output_in_latest_block(&mut locked_wallet, Amount::from_sat(self.utxo_amount));
        }

        // Create another block to confirm the utxos
        insert_checkpoint(
            &mut locked_wallet,
            BlockId {
                height: 43,
                hash: <bitcoin::blockdata::block::BlockHash as bitcoin::hashes::Hash>::all_zeros(),
            },
        );

        drop(locked_wallet);

        wallet
    }
}

/// Implement BitcoinWallet trait for a stub wallet and panic when the function is not implemented
#[async_trait::async_trait]
#[allow(unused)]
impl BitcoinWallet for Wallet<Connection, StaticFeeRate> {
    async fn ensure_broadcasted(
        &self,
        tx: bitcoin::Transaction,
        kind: &str,
    ) -> Result<(Txid, Subscription)> {
        unimplemented!("stub method called erroneously")
    }

    async fn broadcast(
        &self,
        tx: bitcoin::Transaction,
        kind: &str,
    ) -> Result<(Txid, Subscription)> {
        unimplemented!("stub method called erroneously")
    }

    async fn broadcast_without_subscription(
        &self,
        tx: bitcoin::Transaction,
        kind: &str,
    ) -> Result<Txid> {
        unimplemented!("stub method called erroneously")
    }

    async fn balance(&self) -> Result<Amount> {
        unimplemented!("stub method called erroneously")
    }

    async fn balance_info(&self) -> Result<Balance> {
        unimplemented!("stub method called erroneously")
    }

    async fn new_address(&self) -> Result<Address> {
        Wallet::new_address(self).await
    }

    async fn send_to_address(
        &self,
        address: Address,
        amount: Amount,
        spending_fee: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<Psbt> {
        Wallet::send_to_address(
            self,
            address,
            amount,
            spending_fee,
            change_override,
            max_inputs,
        )
        .await
    }

    async fn send_to_address_dynamic_fee(
        &self,
        address: Address,
        amount: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<Psbt> {
        unimplemented!("stub method called erroneously")
    }

    async fn send_to_address_with_apollo_output(
        &self,
        address: Address,
        amount: Amount,
        apollo_address: Address,
        tx_apollo_fee: Amount,
        spending_fee: Amount,
        change_override: Option<Address>,
        max_inputs: Option<usize>,
    ) -> Result<Psbt> {
        Wallet::send_to_address_with_apollo_output(
            self,
            address,
            amount,
            apollo_address,
            tx_apollo_fee,
            spending_fee,
            change_override,
            max_inputs,
        )
        .await
    }

    async fn is_transaction_conflicted(&self, txid: Txid, min_confirmations: u32) -> Result<bool> {
        Wallet::is_transaction_conflicted(self, txid, min_confirmations).await
    }

    fn reserve_outpoints(&self, outpoints: Vec<bitcoin::OutPoint>) {
        Wallet::reserve_outpoints(self, outpoints)
    }

    fn release_outpoint(&self, outpoint: &bitcoin::OutPoint) {
        Wallet::release_outpoint(self, outpoint)
    }

    async fn wallet_spending_transactions(&self) -> Vec<Arc<bitcoin::Transaction>> {
        Wallet::wallet_spending_transactions(self).await
    }

    async fn sweep_balance_to_address_dynamic_fee(&self, address: Address) -> Result<Psbt> {
        unimplemented!("stub method called erroneously")
    }

    async fn sign_and_finalize(&self, psbt: Psbt) -> Result<bitcoin::Transaction> {
        Wallet::sign_and_finalize(self, psbt).await
    }

    fn prove_utxo_ownership(
        &self,
        psbt: &Psbt,
        challenge: utxo_ownership_proof::Challenge,
    ) -> Result<Vec<utxo_ownership_proof::OwnershipProof>> {
        Wallet::prove_utxo_ownership(self, psbt, challenge)
    }

    async fn sync(&self) -> Result<()> {
        unimplemented!("stub method called erroneously")
    }

    async fn health_check(&self) -> Result<()> {
        unimplemented!("stub method called erroneously")
    }

    async fn subscribe_to(&self, tx: Box<dyn Watchable>) -> Subscription {
        unimplemented!("stub method called erroneously")
    }

    async fn status_of_script(&self, tx: &dyn Watchable) -> Result<ScriptStatus> {
        unimplemented!("stub method called erroneously")
    }

    async fn get_raw_transaction(
        &self,
        txid: Txid,
    ) -> Result<Option<std::sync::Arc<bitcoin::Transaction>>> {
        unimplemented!("stub method called erroneously")
    }

    async fn max_giveable_with_optional_apollo(
        &self,
        locking_script_size: usize,
        max_inputs: Option<usize>,
        apollo: Option<ApolloOutputShape>,
    ) -> Result<(Amount, Amount)> {
        Wallet::max_giveable_with_optional_apollo(self, locking_script_size, max_inputs, apollo)
            .await
    }

    async fn estimate_fee(
        &self,
        weight: Weight,
        transfer_amount: Option<Amount>,
    ) -> Result<Amount> {
        Wallet::estimate_fee(self, weight, transfer_amount).await
    }

    async fn estimate_fee_for_target(&self, weight: Weight, target_block: u32) -> Result<Amount> {
        Wallet::estimate_fee_for_target(self, weight, target_block).await
    }

    async fn swap_fee_rate(&self) -> Result<FeeRate> {
        Wallet::swap_fee_rate(self).await
    }

    fn network(&self) -> Network {
        self.network
    }

    fn finality_confirmations(&self) -> u32 {
        unimplemented!("stub method called erroneously")
    }

    async fn wallet_export(&self, role: &str) -> Result<FullyNodedExport> {
        unimplemented!("stub method called erroneously")
    }
}

#[cfg(test)]
mod input_limit_tests {
    use super::*;
    const INPUT_LIMIT: usize = 25;

    #[tokio::test]
    async fn fragmented_wallet_estimate_and_lock_construction_use_the_same_cap() -> Result<()> {
        let wallet = TestWalletBuilder::new(100_000)
            .with_num_utxos(26)
            .build()
            .await;
        let recipient = wallet.new_address().await?;
        let (amount, fee) = wallet
            .max_giveable(recipient.script_pubkey().len(), Some(INPUT_LIMIT))
            .await?;
        assert_eq!(amount + fee, Amount::from_sat(2_500_000));
        let psbt = wallet
            .send_to_address(recipient.clone(), amount, fee, None, Some(INPUT_LIMIT))
            .await?;
        assert_eq!(psbt.inputs.len(), INPUT_LIMIT);
        assert_eq!(psbt.fee()?, fee);
        assert_eq!(psbt.unsigned_tx.output.len(), 1);
        assert_eq!(psbt.unsigned_tx.output[0].value, amount);
        wallet.sign_and_finalize(psbt).await?;
        let error = wallet
            .send_to_address(
                recipient.clone(),
                Amount::from_sat(2_500_000),
                fee,
                None,
                Some(INPUT_LIMIT),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to select transaction inputs")
        );
        assert!(
            wallet
                .send_to_address_dynamic_fee(
                    recipient,
                    Amount::from_sat(2_500_000),
                    None,
                    Some(INPUT_LIMIT)
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn unrestricted_withdrawal_can_spend_every_fragment() -> Result<()> {
        let wallet = TestWalletBuilder::new(100_000)
            .with_num_utxos(30)
            .build()
            .await;
        let recipient = wallet.new_address().await?;
        let (amount, fee) = wallet
            .max_giveable(recipient.script_pubkey().len(), None)
            .await?;
        assert_eq!(amount + fee, Amount::from_sat(3_000_000));
        let psbt = wallet
            .sweep_balance_to_address_dynamic_fee(recipient.clone())
            .await?;
        assert_eq!(psbt.inputs.len(), 30);
        assert_eq!(psbt.fee()?, fee);
        assert_eq!(psbt.unsigned_tx.output[0].value, amount);
        wallet.sign_and_finalize(psbt).await?;
        let psbt = wallet
            .send_to_address_dynamic_fee(recipient, Amount::from_sat(2_800_000), None, None)
            .await?;
        assert!(psbt.inputs.len() > INPUT_LIMIT);
        Ok(())
    }

    #[tokio::test]
    async fn limited_selection_uses_largest_spendable_outputs() -> Result<()> {
        let wallet = TestWalletBuilder::new(100_000)
            .with_num_utxos(30)
            .build()
            .await;
        let largest = wallet.insert_fake_utxo(Amount::from_sat(500_000)).await;
        let second = wallet.insert_fake_utxo(Amount::from_sat(200_000)).await;
        let immature = {
            let mut inner = wallet.wallet.lock().await;
            let tx = Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: bitcoin::absolute::LockTime::ZERO,
                input: vec![bitcoin::TxIn::default()], // null prevout marks a coinbase
                output: vec![bitcoin::TxOut {
                    value: Amount::ONE_BTC,
                    script_pubkey: inner
                        .next_unused_address(KeychainKind::External)
                        .script_pubkey(),
                }],
            };
            let txid = tx.compute_txid();
            let anchor = bdk_chain::ConfirmationBlockTime {
                block_id: inner.latest_checkpoint().block_id(),
                confirmation_time: 0,
            };
            let mut update = bdk_wallet::Update::default();
            update.tx_update.txs.push(Arc::new(tx));
            update.tx_update.anchors.insert((anchor, txid));
            inner.apply_update(update)?;
            assert_eq!(inner.balance().immature, Amount::ONE_BTC);
            bitcoin::OutPoint { txid, vout: 0 }
        };
        let recipient = wallet.new_address().await?;
        let (amount, fee) = wallet
            .max_giveable(recipient.script_pubkey().len(), Some(3))
            .await?;
        assert_eq!(amount + fee, Amount::from_sat(800_000));
        let psbt = wallet
            .send_to_address(recipient.clone(), amount, fee, None, Some(3))
            .await?;
        let selected: Vec<_> = psbt
            .unsigned_tx
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect();
        assert!(selected.contains(&largest) && selected.contains(&second));
        assert!(!selected.contains(&immature));
        assert_eq!(selected.len(), 3);
        let dynamic = wallet
            .send_to_address_dynamic_fee(recipient, Amount::from_sat(750_000), None, Some(3))
            .await?;
        assert_eq!(dynamic.inputs.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn input_limit_must_allow_at_least_one_input() {
        let wallet = TestWalletBuilder::new(100_000).build().await;
        assert!(wallet.max_giveable(22, Some(0)).await.is_err());
        assert!(wallet.max_giveable(22, Some(1)).await.is_ok());
    }

    #[tokio::test]
    async fn unconfirmed_v3_outputs_are_not_spent() -> Result<()> {
        use bdk_wallet::chain::ConfirmationBlockTime;
        use bdk_wallet::test_utils::{insert_anchor, insert_tx};

        let wallet = TestWalletBuilder::new(100_000).build().await;
        let receive = |version, sats| {
            let wallet = &wallet;
            async move {
                let mut bdk = wallet.wallet.lock().await;
                let script_pubkey = bdk
                    .next_unused_address(KeychainKind::External)
                    .script_pubkey();
                let tx = Transaction {
                    version: bitcoin::transaction::Version(version),
                    lock_time: bitcoin::absolute::LockTime::ZERO,
                    input: vec![],
                    output: vec![bitcoin::TxOut {
                        value: Amount::from_sat(sats),
                        script_pubkey,
                    }],
                };
                let txid = tx.compute_txid();
                insert_tx(&mut bdk, tx);
                bitcoin::OutPoint::new(txid, 0)
            }
        };
        let v2_output = receive(2, 30_000).await;
        let v3_output = receive(3, 50_000).await;

        // Drains everything spendable and returns the spent outpoints.
        let drain = || async {
            let recipient = wallet.new_address().await?;
            let (amount, fee) = wallet
                .max_giveable(recipient.script_pubkey().len(), None)
                .await?;
            let psbt = wallet
                .send_to_address(recipient, amount, fee, None, None)
                .await?;
            let spent: Vec<_> = psbt
                .unsigned_tx
                .input
                .iter()
                .map(|input| input.previous_output)
                .collect();
            Ok::<_, anyhow::Error>((amount + fee, spent))
        };

        let (total, spent) = drain().await?;
        assert_eq!(total, Amount::from_sat(130_000));
        assert!(spent.contains(&v2_output));
        assert!(!spent.contains(&v3_output));

        {
            let mut bdk = wallet.wallet.lock().await;
            let block_id = bdk.latest_checkpoint().block_id();
            insert_anchor(
                &mut bdk,
                v3_output.txid,
                ConfirmationBlockTime {
                    block_id,
                    confirmation_time: 0,
                },
            );
        }

        let (total, spent) = drain().await?;
        assert_eq!(total, Amount::from_sat(180_000));
        assert!(spent.contains(&v3_output));
        Ok(())
    }

    #[tokio::test]
    async fn fees_cover_the_signed_transaction() -> Result<()> {
        let sats_per_vb = 10;
        for inputs in [1, INPUT_LIMIT] {
            let wallet = TestWalletBuilder::new(100_000)
                .with_fees(sats_per_vb, 1)
                .with_num_utxos(u8::try_from(inputs)?)
                .build()
                .await;
            let recipient = wallet.new_address().await?;
            let (amount, fee) = wallet
                .max_giveable(recipient.script_pubkey().len(), Some(INPUT_LIMIT))
                .await?;
            let max_giveable = wallet
                .send_to_address(recipient.clone(), amount, fee, None, Some(INPUT_LIMIT))
                .await?;
            let dynamic_fee = wallet
                .send_to_address_dynamic_fee(recipient, amount / 2, None, Some(INPUT_LIMIT))
                .await?;

            for psbt in [max_giveable, dynamic_fee] {
                let fee = psbt.fee()?;
                let signed = wallet.sign_and_finalize(psbt).await?;
                assert!(
                    fee.to_sat() >= sats_per_vb * signed.vsize() as u64,
                    "{fee} for {} vB with {inputs} inputs",
                    signed.vsize()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod apollo_builder_tests {
    use super::*;

    const APOLLO_FEE: Amount = Amount::from_sat(2_000);

    async fn lock_with_apollo_output(
        wallet: &Wallet<Connection, StaticFeeRate>,
    ) -> Result<(Transaction, Address)> {
        let apollo_address = wallet.new_address().await?;
        let psbt = wallet
            .send_to_address_with_apollo_output(
                wallet.new_address().await?,
                Amount::from_sat(10_000),
                apollo_address.clone(),
                APOLLO_FEE,
                Amount::from_sat(1_000),
                Some(wallet.new_address().await?),
                None,
            )
            .await?;
        Ok((wallet.sign_and_finalize(psbt).await?, apollo_address))
    }

    #[tokio::test]
    async fn apollo_transaction_is_built_without_registering_the_lock() -> Result<()> {
        let wallet = TestWalletBuilder::new(100_000).build().await;
        let (lock, apollo_address) = lock_with_apollo_output(&wallet).await?;

        assert_eq!(lock.output[1].script_pubkey, apollo_address.script_pubkey());
        assert_eq!(lock.output[1].value, APOLLO_FEE);

        let psbt = burn_output_to_op_return(&lock, 1, vec![1, 2, 3])?;
        assert_eq!(psbt.fee()?, APOLLO_FEE);
        let apollo = wallet.sign_and_finalize(psbt).await?;

        assert_eq!(apollo.input.len(), 1);
        assert_eq!(apollo.input[0].previous_output.txid, lock.compute_txid());
        assert_eq!(apollo.output.len(), 1);
        assert!(apollo.output[0].script_pubkey.is_op_return());
        assert!(
            wallet
                .wallet
                .lock()
                .await
                .get_tx(lock.compute_txid())
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn reserved_outputs_are_never_selected() -> Result<()> {
        let wallet = TestWalletBuilder::new(100_000).build().await;
        let outpoint = wallet
            .wallet
            .lock()
            .await
            .list_unspent()
            .next()
            .unwrap()
            .outpoint;
        let destination = wallet.new_address().await?;

        wallet.reserve_outpoints([outpoint]);
        assert!(
            wallet
                .send_to_address(
                    destination.clone(),
                    Amount::from_sat(10_000),
                    Amount::from_sat(1_000),
                    None,
                    None
                )
                .await
                .is_err()
        );
        let (max_giveable, _) = wallet.max_giveable(22, None).await?;
        assert_eq!(max_giveable, Amount::ZERO);

        wallet.release_outpoint(&outpoint);
        wallet
            .send_to_address(
                destination,
                Amount::from_sat(10_000),
                Amount::from_sat(1_000),
                None,
                None,
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn max_giveable_excludes_the_apollo_output_and_prices_the_whole_lock() -> Result<()> {
        let wallet = TestWalletBuilder::new(100_000)
            .with_fees(20, 1)
            .build()
            .await;
        let shape = ApolloOutputShape {
            script_size: 22,
            amount: APOLLO_FEE,
            change_script_size: 34,
        };

        let (plain, plain_fee) = wallet.max_giveable(34, None).await?;
        let (with_apollo, fee) = wallet
            .max_giveable_with_optional_apollo(34, None, Some(shape))
            .await?;

        assert!(fee > plain_fee);
        assert_eq!(plain - with_apollo, APOLLO_FEE + (fee - plain_fee));

        // The maximum giveable amount can be locked together with the Apollo output.
        let psbt = wallet
            .send_to_address_with_apollo_output(
                wallet.new_address().await?,
                with_apollo,
                wallet.new_address().await?,
                APOLLO_FEE,
                fee,
                None,
                None,
            )
            .await?;
        assert_eq!(psbt.fee()?, fee);
        Ok(())
    }

    struct HangingFeeRate;

    impl EstimateFeeRate for HangingFeeRate {
        async fn estimate_feerate(&self, _target_block: u32) -> Result<FeeRate> {
            std::future::pending().await
        }

        async fn min_relay_fee(&self) -> Result<FeeRate> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn hanging_fee_estimate_does_not_block_the_balance() -> Result<()> {
        let funded = TestWalletBuilder::new(100_000).build().await;
        let wallet = Wallet {
            wallet: funded.wallet,
            persister: funded.persister,
            electrum_client: Arc::new(HangingFeeRate),
            cached_electrum_fee_estimator: Arc::new(CachedFeeEstimator::new(HangingFeeRate)),
            cached_mempool_fee_estimator: Arc::new(None),
            network: funded.network,
            finality_confirmations: funded.finality_confirmations,
            target_block: funded.target_block,
            xprivkey: funded.xprivkey,
            tauri_handle: None,
            unspendable: funded.unspendable,
        };

        let mut max_giveable = Box::pin(wallet.max_giveable(34, None));
        assert!(futures::poll!(&mut max_giveable).is_pending());

        let balance = tokio::time::timeout(Duration::from_secs(5), wallet.balance()).await??;
        assert_eq!(balance, Amount::from_sat(100_000));
        Ok(())
    }
}
