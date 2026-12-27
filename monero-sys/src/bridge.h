#pragma once

#include <memory>

#ifdef _WIN32
#include <codecvt>
#include <locale>
#include <boost/filesystem/path.hpp>
#endif

#include "../monero/src/wallet/api/wallet2_api.h"
#include "../monero/src/wallet/api/wallet_manager.h"
#include "../monero/src/wallet/api/wallet.h"


/**
 * This file contains some C++ glue code needed to make the FFI work.
 * This consists mainly of two use-cases:
 *
 *  1. Work arounds around CXX limitations.
 *  2. Hooking into the C++ logging system to forward the messages to Rust.
 *
 *  1. Work arounds:
 *     - CXX doesn't support static methods as yet, so we define free functions here that
 *       simply call the appropriate static methods.
 *     - CXX also doesn't support returning strings by value from C++ to Rust, so we wrap
 *       those in a unique_ptr/shared_ptr.
 *       ATTENTION: unique_ptr will delete the object on drop,
 *       verify that you actually OWN the object before wrapping it in a unique_ptr. Use shared_ptr otherwise
 *     - CXX doesn't support optional arguments, so we make thin wrapper functions that either
 *       take the argument or not.
 *
 *  2. Hooking into the C++ logging system:
 *     - We install a custom callback to the easylogging++ logging system that forwards
 *       all log messages to Rust.
 */

/**
 * This adds some glue to the Monero namespace to make the ffi work.
 * Mostly work arounds for CXX limitations.
 */
namespace Monero
{
    using ConnectionStatus = Wallet::ConnectionStatus;

    inline void useUtf8Paths()
    {
#ifdef _WIN32
        static const std::locale previous = boost::filesystem::path::imbue(
            std::locale(std::locale::classic(), new std::codecvt_utf8_utf16<wchar_t>));
#endif
    }

    /**
     * CXX doesn't support static methods as yet, so we define free functions here that simply
     * call the appropriate static methods.
     */
    inline WalletManager *getWalletManager()
    {
        useUtf8Paths();

        // This causes the wallet start logging.
        // This is useful for debugging.
        // We enable the maximum log level since we capture
        // and forward the logs to tracing anyway, which has a seperate level control
        WalletManagerFactory::setLogLevel(4);

        auto *manager = Monero::WalletManagerFactory::getWalletManager();
        return manager;
    }

    /**
     * CXX also doesn't support returning strings by value from C++ to Rust, so we wrap those
     * in a unique_ptr.
     */
    inline std::unique_ptr<std::string> address(const Wallet &wallet, uint32_t account_index, uint32_t address_index)
    {
        auto addr = wallet.address(account_index, address_index);
        return std::make_unique<std::string>(addr);
    }

    inline void rescanBlockchainAsync(Wallet &wallet)
    {
        wallet.rescanBlockchainAsync();
    }

    inline void pauseRefresh(Wallet &wallet)
    {
        wallet.pauseRefresh();
    }

    inline void stop(Wallet &wallet)
    {
        wallet.stop();
    }

    inline void startRefresh(Wallet &wallet)
    {
        wallet.startRefresh();
    }

    inline size_t numSubaddresses(const Wallet &wallet, uint32_t account_index)
    {
        return wallet.numSubaddresses(account_index);
    }

    inline std::unique_ptr<std::string> getSubaddressLabel(const Wallet &wallet,
                                                           uint32_t account_index,
                                                           uint32_t address_index)
    {
        auto label = wallet.getSubaddressLabel(account_index, address_index);
        return std::make_unique<std::string>(label);
    }

    /**
     * Same as for [`address`]
     */
    inline std::unique_ptr<std::string> walletManagerErrorString(WalletManager &manager)
    {
        auto err = manager.errorString();
        return std::make_unique<std::string>(err);
    }

    /**
     * Get the error string of a pending transaction.
     */
    inline std::unique_ptr<std::string> pendingTransactionErrorString(const PendingTransaction &tx)
    {
        auto err = tx.errorString();
        return std::make_unique<std::string>(err);
    }

    inline std::unique_ptr<std::string> pendingTransactionRawTxHex(const PendingTransaction &tx, const std::string &tx_hash)
    {
        return std::make_unique<std::string>(tx.rawTxHex(tx_hash));
    }

    /**
     * Wrapper for Wallet::checkTxKey to accommodate passing std::string by reference.
     * The original API takes the tx_key parameter by value which is not compatible
     * with cxx. Taking it by const reference here allows us to expose the function
     * to Rust safely while still calling the original method internally.
     */
    inline bool checkTxKey(
        Wallet &wallet,
        const std::string &txid,
        const std::string &tx_key,
        const std::string &address,
        uint64_t &received,
        bool &in_pool,
        uint64_t &confirmations)
    {
        return wallet.checkTxKey(txid, tx_key, address, received, in_pool, confirmations);
    }

    inline bool scanTransaction(Wallet &wallet, const std::string &txid)
    {
        std::vector<std::string> txids;
        txids.push_back(txid.c_str());
        return wallet.scanTransactions(txids);
    }

    /**
     * Get the path of the wallet.
     */
    inline std::unique_ptr<std::string> walletPath(const Wallet &wallet)
    {
        return std::make_unique<std::string>(wallet.path());
    }

    /**
     * A wrapper around Wallet::createTransaction which passes sensible defaults and doesn't
     * require an optional argument which CXX doesn't support.
     */
    inline PendingTransaction *createTransaction(
        Wallet &wallet,
        const std::string &dest_address,
        uint64_t amount)
    {
        return wallet.createTransaction(dest_address, "", Monero::optional<uint64_t>(amount), 0, PendingTransaction::Priority_Default);
    }

    /**
     * Create a transaction that spends all the unlocked balance to a single destination.
     */
    inline PendingTransaction *createSweepTransaction(
        Wallet &wallet,
        const std::string &dest_address)
    {
        return wallet.createTransaction(dest_address, "", Monero::optional<uint64_t>(), 0, PendingTransaction::Priority_Default);
    }

    /**
     * Creates a transaction that pays a list of (address, amount) destinations.
     * If subtract_fee_from_outputs is true, the fee is taken from the largest output
     * (used to drain the wallet to the destinations); otherwise the wallet pays the
     * fee and produces a change output.
     */
    inline PendingTransaction *createTransactionMultiDest(
        Wallet &wallet,
        const std::vector<std::string> &dest_addresses,
        const std::vector<uint64_t> &amounts,
        // If set to true, the fee will be subtracted from output with the highest amount
        // If set to false, the fee will be paid by the wallet and the exact amounts will be sent to the destinations
        bool subtract_fee_from_outputs)
    {
        size_t n = dest_addresses.size();

        // Check if we have any destinations at all
        if (n == 0)
        {
            // wallet.setStatusError("Number of destinations must be greater than 0");
            return nullptr;
        }

        // Check if the number of destinations and amounts match
        if (amounts.size() != n)
        {
            // wallet.setStatusError("Number of destinations and amounts must match");
            return nullptr;
        }

        // Build the actual multi‐dest transaction
        // No change left -> wallet drops it
        // N outputs, fee should be the same as the one estimated above

        // Find the highest output and choose it for subtract_fee_indices
        std::set<uint32_t> subtract_fee_indices;

        // If subtract_fee_from_outputs = false, this will not be executed and
        // subtract_fee_indices will remain empty which symbolizes that the fee will be paid by the wallet
        // and the exact amounts will be sent to the destinations
        if (subtract_fee_from_outputs)
        {
            auto max_it = std::max_element(amounts.begin(), amounts.end());
            size_t max_index = std::distance(amounts.begin(), max_it);
            subtract_fee_indices.insert(static_cast<uint32_t>(max_index));
        }

        return wallet.createTransactionMultDest(
            dest_addresses,
            "", // No Payment ID
            Monero::optional<std::vector<uint64_t>>(amounts),
            0, // No mixin count
            PendingTransaction::Priority_Default,
            0,                     // subaddr_account
            {},                    // subaddr_indices
            subtract_fee_indices); // Subtract fee from all outputs
    }

    inline bool setWalletDaemon(Wallet &wallet, const std::string &daemon_address, bool try_ssl)
    {
        std::string ssl = try_ssl ? "autodetect" : "disabled";
        return wallet.setDaemon(daemon_address, ssl);
    }

    /**
     * Sign a message with the wallet's private key
     */
    inline std::unique_ptr<std::string> signMessage(Wallet &wallet, const std::string &message, const std::string &address, bool sign_with_view_key)
    {
        auto signature = wallet.signMessage(message, address, sign_with_view_key);
        return std::make_unique<std::string>(signature);
    }

    /**
     * Get a reserve proof that proves the wallet has a certain amount of Monero.
     * If `all` is true, proves the entire balance; otherwise proves at least `amount` piconero.
     */
    inline std::unique_ptr<std::string> getReserveProof(const Wallet &wallet, bool all, uint32_t account_index, uint64_t amount, const std::string &message)
    {
        auto proof = wallet.getReserveProof(all, account_index, amount, message);
        return std::make_unique<std::string>(proof);
    }

    /**
     * Check a reserve proof against an address.
     * Returns true if the check completed without errors, false if an error occurred
     * (e.g., invalid address, address is a subaddress, or exception during verification).
     * The `good` out-parameter indicates whether the proof is actually valid.
     * `total` and `spent` are in piconero.
     */
    inline bool checkReserveProof(
        const Wallet &wallet,
        const std::string &address,
        const std::string &message,
        const std::string &signature,
        bool &good,
        uint64_t &total,
        uint64_t &spent)
    {
        return wallet.checkReserveProof(address, message, signature, good, total, spent);
    }

    /**
     * Get the seed of the wallet.
     */
    inline std::unique_ptr<std::string> walletSeed(const Wallet &wallet, const std::string &seed_offset)
    {
        auto seed = wallet.seed(seed_offset);
        return std::make_unique<std::string>(seed);
    }

    /**
     * Get the transaction ids of a pending transaction.
     *
     * A pending transaction can contain multiple transactions, so we return a vector of txids.
     */
    inline std::unique_ptr<std::vector<std::string>> pendingTransactionTxIds(const PendingTransaction &tx)
    {
        return std::make_unique<std::vector<std::string>>(tx.txid());
    }

    inline uint64_t pendingTransactionFee(const PendingTransaction &tx)
    {
        return tx.fee();
    }

    inline uint64_t pendingTransactionAmount(const PendingTransaction &tx)
    {
        return tx.amount();
    }

    inline std::unique_ptr<std::string> walletFilename(const Wallet &wallet)
    {
        return std::make_unique<std::string>(wallet.filename());
    }

    inline void vector_string_push_back(
        std::vector<std::string> &v,
        const std::string &s)
    {
        v.push_back(s);
    }

    /**
     * Get the hash of a transaction from TransactionInfo.
     */
    inline std::unique_ptr<std::string> transactionInfoHash(const TransactionInfo &tx_info)
    {
        return std::make_unique<std::string>(tx_info.hash());
    }

    /**
     * Get the timestamp of a transaction from TransactionInfo.
     */
    inline uint64_t transactionInfoTimestamp(const TransactionInfo &tx_info)
    {
        return static_cast<uint64_t>(tx_info.timestamp());
    }

    inline uint32_t transactionInfoSubaddrAccount(const TransactionInfo &tx_info)
    {
        return tx_info.subaddrAccount();
    }

    inline std::unique_ptr<std::vector<uint32_t>> transactionInfoSubaddrIndices(const TransactionInfo &tx_info)
    {
        auto indices_set = tx_info.subaddrIndex();
        auto vec = std::make_unique<std::vector<uint32_t>>();
        vec->reserve(indices_set.size());
        for (auto const &idx : indices_set) {
            vec->push_back(idx);
        }
        return vec;
    }

    // Method-style overloads so Rust can call via `wallet.pinned().transactionInfoSubaddr*(&tx_info)`
    inline uint32_t transactionInfoSubaddrAccount(Wallet & /*wallet*/, const TransactionInfo &tx_info)
    {
        return transactionInfoSubaddrAccount(tx_info);
    }

    inline std::unique_ptr<std::vector<uint32_t>> transactionInfoSubaddrIndices(Wallet & /*wallet*/, const TransactionInfo &tx_info)
    {
        return transactionInfoSubaddrIndices(tx_info);
    }

    /**
     * Get subaddress indices for a given account with balance.
     * strict: If true, only includes confirmed and unlocked balance.
     *         If false, pending and unconfirmed transactions are also included.
     */
    inline std::unique_ptr<std::vector<uint32_t>> walletBalancePerSubaddrIndices(Wallet &wallet, uint32_t account_index, bool strict)
    {
        auto *impl = dynamic_cast<WalletImpl*>(&wallet);
        auto indices = std::make_unique<std::vector<uint32_t>>();
        if (!impl) return indices;

        auto map = impl->balancePerSubaddress(account_index, strict);
        indices->reserve(map.size());
        for (const auto &p : map) indices->push_back(p.first);
        return indices;
    }

    /*
     * Get balance amounts received by subaddresses by a given account.
     * strict: If true, only includes confirmed and unlocked balance.
     *          If false, pending and unconfirmed transactions are also included.
     */
    inline std::unique_ptr<std::vector<uint64_t>> walletBalancePerSubaddrAmounts(Wallet &wallet, uint32_t account_index, bool strict)
    {
        auto *impl = dynamic_cast<WalletImpl*>(&wallet);
        auto amounts = std::make_unique<std::vector<uint64_t>>();
        if (!impl) return amounts;

        auto map = impl->balancePerSubaddress(account_index, strict);
        amounts->reserve(map.size());
        for (const auto &p : map) amounts->push_back(p.second);
        return amounts;
    }

    inline std::unique_ptr<std::vector<uint32_t>> walletUnlockedBalancePerSubaddrIndices(Wallet &wallet, uint32_t account_index, bool strict)
    {
        auto *impl = dynamic_cast<WalletImpl*>(&wallet);
        auto indices = std::make_unique<std::vector<uint32_t>>();
        if (!impl) return indices;

        auto map = impl->unlockedBalancePerSubaddress(account_index, strict);
        indices->reserve(map.size());
        for (const auto &p : map) indices->push_back(p.first);
        return indices;
    }

    inline std::unique_ptr<std::vector<uint64_t>> walletUnlockedBalancePerSubaddrAmounts(Wallet &wallet, uint32_t account_index, bool strict)
    {
        auto *impl = dynamic_cast<WalletImpl*>(&wallet);
        auto amounts = std::make_unique<std::vector<uint64_t>>();
        if (!impl) return amounts;

        auto map = impl->unlockedBalancePerSubaddress(account_index, strict);
        amounts->reserve(map.size());
        for (const auto &p : map) amounts->push_back(p.second);
        return amounts;
    }

    inline void addSubaddress(Wallet &wallet, uint32_t account_index, const std::string &label)
    {
        auto *sub = wallet.subaddress();
        sub->addRow(account_index, label);
    }

    inline void setSubaddressLabel(Wallet &wallet, uint32_t account_index, uint32_t address_index, const std::string &label)
    {
        auto *sub = wallet.subaddress();
        sub->setLabel(account_index, address_index, label);
    }

    // bridge.h
#pragma once
#include <string>
#include <cstdint>
#include "wallet/api/wallet2_api.h"

    using CB_StringU64 = uintptr_t;
    using CB_U64 = uintptr_t;
    using CB_Void = uintptr_t;
    using CB_Reorg = uintptr_t;
    using CB_String = uintptr_t;
    using CB_GetPassword = uintptr_t;

    class FunctionBasedListener final : public Monero::WalletListener
    {
    public:
        FunctionBasedListener(
            CB_StringU64 on_spent,
            CB_StringU64 on_received,
            CB_StringU64 on_unconfirmed_received,
            CB_U64 on_new_block,
            CB_Void on_updated,
            CB_Void on_refreshed,
            CB_Reorg on_reorg,
            CB_String on_pool_tx_removed,
            CB_GetPassword on_get_password)
            : on_spent_(on_spent),
              on_received_(on_received),
              on_unconfirmed_received_(on_unconfirmed_received),
              on_new_block_(on_new_block),
              on_updated_(on_updated),
              on_refreshed_(on_refreshed),
              on_reorg_(on_reorg),
              on_pool_tx_removed_(on_pool_tx_removed),
              on_get_password_(on_get_password) {}

        void moneySpent(const std::string &txid, uint64_t amt) override
        {
            if (on_spent_)
            {
                auto *spent = reinterpret_cast<void (*)(const std::string &, uint64_t)>(on_spent_);
                spent(txid, amt);
            }
        }

        void moneyReceived(const std::string &txid, uint64_t amt) override
        {
            if (on_received_)
            {
                auto *received = reinterpret_cast<void (*)(const std::string &, uint64_t)>(on_received_);
                received(txid, amt);
            }
        }

        void unconfirmedMoneyReceived(const std::string &txid, uint64_t amt) override
        {
            if (on_unconfirmed_received_)
            {
                auto *unconfirmed_received = reinterpret_cast<void (*)(const std::string &, uint64_t)>(on_unconfirmed_received_);
                unconfirmed_received(txid, amt);
            }
        }

        void newBlock(uint64_t h) override
        {
            if (on_new_block_)
            {
                auto *new_block = reinterpret_cast<void (*)(uint64_t)>(on_new_block_);
                new_block(h);
            }
        }

        void updated() override
        {
            if (on_updated_)
            {
                auto *updated = reinterpret_cast<void (*)()>(on_updated_);
                updated();
            }
        }

        void refreshed() override
        {
            if (on_refreshed_)
            {
                auto *refreshed = reinterpret_cast<void (*)()>(on_refreshed_);
                refreshed();
            }
        }

        void onReorg(uint64_t h, uint64_t d, size_t t) override
        {
            if (on_reorg_)
            {
                auto *reorg = reinterpret_cast<void (*)(uint64_t, uint64_t, size_t)>(on_reorg_);
                reorg(h, d, t);
            }
        }

        void onPoolTxRemoved(const std::string &txid) override
        {
            if (on_pool_tx_removed_)
            {
                auto *pool_tx_removed = reinterpret_cast<void (*)(const std::string &)>(on_pool_tx_removed_);
                pool_tx_removed(txid);
            }
        }

        optional<std::string> onGetPassword(const char *reason) override
        {
            if (on_get_password_)
            {
                auto *get_password = reinterpret_cast<const char *(*)(const std::string &)>(on_get_password_);
                return std::string(get_password(reason));
            }
            return optional<std::string>();
        }

    private:
        CB_StringU64 on_spent_;
        CB_StringU64 on_received_;
        CB_StringU64 on_unconfirmed_received_;
        CB_U64 on_new_block_;
        CB_Void on_updated_;
        CB_Void on_refreshed_;
        CB_Reorg on_reorg_;
        CB_String on_pool_tx_removed_;
        CB_GetPassword on_get_password_;
    };

    extern "C"
    {
        WalletListener *create_listener(
            CB_StringU64 on_spent,
            CB_StringU64 on_received,
            CB_StringU64 on_unconfirmed_received,
            CB_U64 on_new_block,
            CB_Void on_updated,
            CB_Void on_refreshed,
            CB_Reorg on_reorg,
            CB_String on_pool_tx_removed,
            CB_GetPassword on_get_password)
        {
            return new FunctionBasedListener(
                on_spent, on_received, on_unconfirmed_received, on_new_block,
                on_updated, on_refreshed, on_reorg, on_pool_tx_removed, on_get_password);
        }

        void destroy_listener(FunctionBasedListener *p) { delete p; }
    }
}

#include "easylogging++.h"
#include "bridge.h"
#include "monero-sys/src/bridge.rs.h"
    

/**
 * This section is us capturing the log messages from easylogging++
 * and forwarding it to rust's tracing.
 */
namespace monero_rust_log
{
    // static variable to make sure we don't install twice.
    bool installed = false;
    std::string span_name;

    /**
     * A dispatch callback that forwards all log messages to Rust.
     */
    class RustDispatch final : public el::LogDispatchCallback
    {
    protected:
        void handle(const el::LogDispatchData *data) noexcept override
        {
            if (!installed)
                return;

            // Get the log message.
            auto *m = data->logMessage();

            // Convert the log level to an int for easier ffi
            // (couldn't get the damn enum to work).
            uint8_t level;
            switch (m->level())
            {
            case el::Level::Trace:
                level = 0;
                break;
            case el::Level::Debug:
                level = 0; // monero prints a LOT of debug messages, so we mark them as trace logs as well
                break;
            case el::Level::Info:
                level = 2;
                break;
            case el::Level::Warning:
                level = 3;
                break;
            case el::Level::Error:
            case el::Level::Fatal:
                level = 4;
                break;
            default:
                level = 1; // Default to debug.
                break;
            }

            // Call the rust function to forward the log message.
            monero_rust_log::forward_cpp_log(
                span_name.c_str(),
                level,
                m->file().length() > 0 ? m->file() : "",
                m->line(),
                m->func(),
                m->message());
        }
    };

    /**
     * Install a callback to the easylogging++ logging system that forwards all log
     * messages to Rust.
     */
    inline void install_log_callback(const std::string &name)
    {
        if (installed)
            return;
        installed = true;
        span_name = std::string(name);

        // Pass all log messages to the RustDispatch callback above.
        el::Helpers::installLogDispatchCallback<RustDispatch>("rust-forward");

        // Disable all existing easylogging++ log writers such that messages are **only**
        // forwarded through the RustDispatch callback above. This prevents them from
        // being printed directly to stdout/stderr or written to files.
        el::Loggers::reconfigureAllLoggers(el::ConfigurationType::ToStandardOutput, "false");
        el::Loggers::reconfigureAllLoggers(el::ConfigurationType::ToFile, "false");

        // Create a default configuration such that newly created loggers will not
        // print to stdout/stderr or files by default.
        el::Configurations defaultConf;
        defaultConf.set(el::Level::Global, el::ConfigurationType::ToStandardOutput, "false");
        defaultConf.set(el::Level::Global, el::ConfigurationType::ToFile, "false");
        el::Loggers::setDefaultConfigurations(defaultConf, true /* enable default for new loggers */);

        // Disable the PERF logger, which measures... some performance stuff:
        // 2025-05-12T23:45:19.517995Z  INFO monero_cpp: PERF      364    process_new_transaction function="tools::LoggingPerformanceTimer::~LoggingPerformanceTimer()"
        // 2025-05-12T23:45:19.518013Z  INFO monero_cpp: PERF             ---------- function="tools::LoggingPerformanceTimer::LoggingPerformanceTimer(const std::string &, const std::string &, uint64_t, el::Level)"
        el::Configurations perfConf;
        perfConf.set(el::Level::Global, el::ConfigurationType::Enabled, "false");
        el::Logger *perfLogger = el::Loggers::getLogger("PERF");
        perfLogger->configure(perfConf);
    }

    /**
     * Uninstall the log callback
     */
    inline void uninstall_log_callback()
    {
        el::Helpers::uninstallLogDispatchCallback<RustDispatch>("rust-forward");
        el::Loggers::flushAll();

        installed = false;
    }
} // namespace

#include <map>
#include <vector>
#include <string>

using String = std::string;
using StringMap = std::map<String, String>;
using StringVec = std::vector<String>;

#ifdef __ANDROID__
using MoneroSysAccountTagsPair = std::pair<StringMap, StringVec>;
void monero_sys_account_tags_pair_dtor(MoneroSysAccountTagsPair* p) asm("_ZNSt6__ndk14pairINS_3mapINS_12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEEES7_NS_4lessIS7_EENS5_INS0_IKS7_S7_EEEEEENS_6vectorIS7_NS5_IS7_EEEEED1Ev");
__attribute__((weak)) void monero_sys_account_tags_pair_dtor(MoneroSysAccountTagsPair* p) { p->~MoneroSysAccountTagsPair(); }
#else
// The following is a hack to ensure the linker includes the pair destructor in the binary
static std::pair<StringMap, StringVec> _monero_sys_pair_instantiation;
#endif

namespace Monero
{

    inline std::unique_ptr<std::vector<TxKey>> pendingTransactionTxKeys(const PendingTransaction &tx, const std::string &tx_hash)
    {
        const std::vector<std::tuple<std::string, std::string, std::string>> tuple_keys = tx.txKeys(tx_hash);
        std::unique_ptr<std::vector<TxKey>> result = std::make_unique<std::vector<TxKey>>();
        result->reserve(tuple_keys.size());
        
        for (const auto& [tx, addr, key] : tuple_keys) {
            result->emplace_back(TxKey{
                std::make_unique<std::string>(tx),
                std::make_unique<std::string>(addr),
                std::make_unique<std::string>(key)
            });
        }
        
        return result;
    }

    // Adapter class that forwards Monero::WalletListener callbacks to Rust
    class RustListenerAdapter final : public Monero::WalletListener
    {
    public:
        explicit RustListenerAdapter(rust::Box<wallet_listener::WalletListenerBox> listener)
            : inner_(std::move(listener)) {}

        // --- Required overrides ------------------------------------------------
        void moneySpent(const std::string &txid, uint64_t amount) override
        {
            wallet_listener::money_spent(*inner_, txid, amount);
        }

        void moneyReceived(const std::string &txid, uint64_t amount) override
        {
            wallet_listener::money_received(*inner_, txid, amount);
        }

        void unconfirmedMoneyReceived(const std::string &txid, uint64_t amount) override
        {
            wallet_listener::unconfirmed_money_received(*inner_, txid, amount);
        }

        void newBlock(uint64_t height) override
        {
            wallet_listener::new_block(*inner_, height);
        }

        void updated() override
        {
            wallet_listener::updated(*inner_);
        }

        void refreshed() override
        {
            wallet_listener::refreshed(*inner_);
        }

        void onReorg(std::uint64_t height, std::uint64_t blocks_detached, std::size_t transfers_detached) override
        {
            wallet_listener::on_reorg(*inner_, height, blocks_detached, transfers_detached);
        }

        optional<std::string> onGetPassword(const char * /*reason*/) override
        {
            return optional<std::string>(); // Not implemented
        }

        void onPoolTxRemoved(const std::string &txid) override
        {
            wallet_listener::pool_tx_removed(*inner_, txid);
        }

    private:
        rust::Box<wallet_listener::WalletListenerBox> inner_;
    };

} // namespace Monero

namespace wallet_listener
{
    Monero::WalletListener *create_rust_listener_adapter(rust::Box<WalletListenerBox> listener)
    {
        return new Monero::RustListenerAdapter(std::move(listener));
    }

    void destroy_rust_listener_adapter(Monero::WalletListener *ptr)
    {
        delete ptr;
    }
}
