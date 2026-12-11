//! EvmSketch-based gas estimation module.
//!
//! This module provides Anvil-free gas estimation using sp1-contract-call's
//! EvmSketch for simulating StateChangeHandler execution.
//!
//! State updates are extracted using the shared `core::trace` module
//! via `debug_traceTransaction`, and gas estimation is delegated to the
//! `gas-analyzer-estimator` crate which uses revm directly.

use alloy::primitives::{Address, B256, Bytes, FixedBytes, TxKind, U256, keccak256};
use alloy::rpc::types::eth::TransactionRequest;
use alloy::rpc::types::trace::geth::{CallFrame, DiffMode};
use alloy_eips::BlockId;
use alloy_eips::BlockNumberOrTag;
use alloy_genesis::ChainConfig;
use alloy_hardforks::{EthereumChainHardforks, EthereumHardfork, EthereumHardforks, ForkCondition};
use alloy_provider::Provider;
use alloy_provider::RootProvider;
use alloy_provider::ext::DebugApi;
use alloy_provider::network::{AnyNetwork, Ethereum};
use anyhow::{Context as _, Result, anyhow, bail};
use futures::stream::{self, StreamExt, TryStreamExt};
use lru::LruCache;
use reth_primitives::EthPrimitives;
use revm::database::CacheDB;
use revm::primitives::hardfork::SpecId;
use sp1_cc_client_executor::{ContractCalldata, ContractInput};
use sp1_cc_host_executor::{EvmSketch, Genesis};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

/// Ethereum mainnet chain ID.
pub const MAINNET_CHAIN_ID: u64 = 1;
/// Ethereum Sepolia chain ID.
pub const SEPOLIA_CHAIN_ID: u64 = 11_155_111;
/// Gnosis Chain chain ID.
pub const GNOSIS_CHAIN_ID: u64 = 100;

/// Map a chain ID to the corresponding `Genesis` for `EvmSketch` and the
/// matching `EthereumChainHardforks` for spec derivation.
///
/// Unsupported chain IDs return an error rather than silently defaulting to
/// mainnet, which would produce a wrong `SpecId` whenever the active hardfork
/// on the target chain differs from mainnet at the same height/timestamp.
pub fn chain_id_to_genesis_and_spec(chain_id: u64) -> Result<(Genesis, EthereumChainHardforks)> {
    match chain_id {
        MAINNET_CHAIN_ID => Ok((Genesis::Mainnet, EthereumChainHardforks::mainnet())),
        SEPOLIA_CHAIN_ID => Ok((Genesis::Sepolia, EthereumChainHardforks::sepolia())),
        GNOSIS_CHAIN_ID => Ok((Genesis::Custom(gnosis_chain_config()), gnosis_hardforks())),
        other => Err(anyhow!(
            "unsupported chain id {other}: only mainnet ({}), sepolia ({}), and gnosis ({}) are supported",
            MAINNET_CHAIN_ID,
            SEPOLIA_CHAIN_ID,
            GNOSIS_CHAIN_ID,
        )),
    }
}

fn gnosis_chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: GNOSIS_CHAIN_ID,
        homestead_block: Some(0),
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        berlin_block: Some(16_101_500),
        london_block: Some(19_040_000),
        shanghai_time: Some(1_690_889_660),
        cancun_time: Some(1_710_181_820),
        prague_time: Some(1_746_021_820),
        ..Default::default()
    }
}

fn gnosis_hardforks() -> EthereumChainHardforks {
    // Paris (Merge, Dec-08-2022) is omitted: its TTD-based ForkCondition has no
    // fork_block, so is_paris_active_at_block always returns false. This is
    // harmless because all current Gnosis blocks are post-Shanghai, and
    // spec_by_timestamp_and_block_number checks timestamp forks first.
    EthereumChainHardforks::new([
        (EthereumHardfork::Frontier, ForkCondition::Block(0)),
        (EthereumHardfork::Homestead, ForkCondition::Block(0)),
        (EthereumHardfork::Tangerine, ForkCondition::Block(0)),
        (EthereumHardfork::SpuriousDragon, ForkCondition::Block(0)),
        (EthereumHardfork::Byzantium, ForkCondition::Block(0)),
        (EthereumHardfork::Constantinople, ForkCondition::Block(0)),
        (EthereumHardfork::Petersburg, ForkCondition::Block(0)),
        (EthereumHardfork::Istanbul, ForkCondition::Block(0)),
        (EthereumHardfork::Berlin, ForkCondition::Block(16_101_500)),
        (EthereumHardfork::London, ForkCondition::Block(19_040_000)),
        (
            EthereumHardfork::Shanghai,
            ForkCondition::Timestamp(1_690_889_660),
        ),
        (
            EthereumHardfork::Cancun,
            ForkCondition::Timestamp(1_710_181_820),
        ),
        (
            EthereumHardfork::Prague,
            ForkCondition::Timestamp(1_746_021_820),
        ),
    ])
}

/// Whether the chain runs Glamsterdam at `timestamp`. This revm predates it, so such blocks are
/// priced under Osaka: the state-update program is unaffected, but gas figures and gas-sensitive
/// execution can differ from the chain (#217). Glamsterdam's execution fork is `Amsterdam`, which
/// only Sepolia schedules today; mainnet and `gnosis_hardforks()` don't.
fn runs_unsupported_hardfork(hardforks: &EthereumChainHardforks, timestamp: u64) -> bool {
    hardforks.is_amsterdam_active_at_timestamp(timestamp)
}

fn warn_if_unsupported_hardfork(chain_id: u64, hardforks: &EthereumChainHardforks, timestamp: u64) {
    // Once per process, not per chain: every build on a post-fork chain would otherwise repeat it.
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if runs_unsupported_hardfork(hardforks, timestamp)
        && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        tracing::warn!(
            chain_id,
            "chain runs Glamsterdam but this revm predates it; pricing under Osaka, so gas \
             estimates and gas-sensitive execution may differ from the chain"
        );
    }
}

mod local_scan;
mod read_cache;
pub mod revert_trace;
pub mod simple_rpc_db;
use simple_rpc_db::{SimpleRpcDb, prefetch_slots_into_cache};

// Re-exported so downstream consumers (e.g. the Gas Killer service) can name
// the profile and recognise an EVM failure without a direct gas-analyzer-core dependency.
pub use gas_analyzer_core::SimProfile;
pub use gas_analyzer_core::nested;
pub use gas_analyzer_core::trace::EvmFailure;

pub use gas_analyzer_core::nested::frame_tree_total;
use gas_analyzer_core::nested::{
    FrameProgram, NestingCostModel, compute_frame_tree_canonical,
    compute_frame_tree_canonical_running_reads, without_nested_ops,
};
use gas_analyzer_core::observe::{drop_code_reads_of, unpin_stateless_reads};
use gas_analyzer_core::sim_profile::STATE_TRACKER_SLOT;
use gas_analyzer_core::{
    Opcode, PrestateEligibility, SignatureType, StateUpdate, build_state_updates_from_prestate,
    classify_prestate_eligibility, compute_state_updates, compute_state_updates_canonical,
    encode_state_updates_to_abi, estimate_gas_from_operations, extract_operation_counts_from_trace,
    frame_failure, static_observation, validate_unbounded_cost, validate_unbounded_tree_cost,
};
use gas_analyzer_estimator::SimEnvOpts;
pub use gas_analyzer_estimator::{PrecedingTx, reverting_context};
use gas_analyzer_rpc::{
    MuxedTraces, authorities, get_call_frame_from_call_with_profile,
    get_observation_from_call_with_profile, get_prestate_diff_and_call_frame_with_profile,
    get_prestate_diff_from_call_with_profile, get_prestate_from_call_with_profile,
    get_trace_from_call_with_profile, resolve_code_hashes, sets_code,
};

// ============================================================================
// Executor Types
// ============================================================================

/// The default provider type for EvmSketchExecutor
pub type DefaultProvider = RootProvider<AnyNetwork>;
/// The default primitives type
pub type DefaultPrimitives = EthPrimitives;
/// The default executor type
pub type DefaultEvmSketchExecutor = EvmSketchExecutor<DefaultProvider, DefaultPrimitives>;

// ============================================================================
// Executor Cache
// ============================================================================

/// Thread-safe LRU cache of pre-built [`DefaultEvmSketchExecutor`]s, with a
/// companion provider cache so the same HTTP connection pool is reused across
/// all `debug_traceCall` requests to the same endpoint.
///
/// An executor cache miss costs ~50–70 ms (1× `eth_getBlockByNumber`) once the
/// chain ID for that URL is known; the very first miss per URL also pays
/// `eth_chainId` (~16–50 ms extra). An executor is safe to reuse across requests
/// at the same block height: `sim_env()` reads only immutable header fields, and
/// each gas estimate constructs its own `CacheDB`. Executors are keyed by
/// `(rpc_url, block_number)`. Trace providers are keyed by `rpc_url` only — a
/// single [`RootProvider`] is shared across all block heights for the same
/// endpoint, avoiding repeated TCP/TLS handshakes.
///
/// Chain ID is static per network: it is fetched once per RPC URL and reused
/// across all block-number entries for that URL, eliminating one `eth_chainId`
/// round-trip (~16–50 ms) on every subsequent executor cache miss.
///
/// A capacity of 4 covers all realistic burst scenarios on mainnet (~12 s blocks).
pub struct EvmSketchExecutorCache {
    inner: Mutex<LruCache<(String, u64), Arc<DefaultEvmSketchExecutor>>>,
    chain_ids: Mutex<HashMap<String, u64>>,
    /// One `RootProvider<Ethereum>` per RPC URL, used for `debug_traceCall`.
    /// `RootProvider` is `Clone` (Arc-backed), so callers share one HTTP
    /// connection pool rather than creating a new one per invocation.
    trace_providers: Mutex<HashMap<String, RootProvider<Ethereum>>>,
    /// What each trace endpoint has shown about `muxTracer` and the local replay's environment
    /// probe, by RPC URL.
    mux_support: Mutex<HashMap<String, Arc<MuxSupport>>>,
}

impl EvmSketchExecutorCache {
    /// Create a new cache with the given capacity.
    ///
    /// # Panics
    /// Panics if `capacity` is zero.
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(LruCache::new(
                NonZeroUsize::new(capacity).expect("cache capacity must be non-zero"),
            )),
            chain_ids: Mutex::new(HashMap::new()),
            trace_providers: Mutex::new(HashMap::new()),
            mux_support: Mutex::new(HashMap::new()),
        }
    }

    /// Return a cached trace provider for `rpc_url`, creating one if absent.
    ///
    /// The provider is a `RootProvider<Ethereum>` (built via
    /// `ProviderBuilder::new().connect_http`) so it satisfies the
    /// `Provider + DebugApi` bounds required by `get_trace_from_call`.
    /// Subsequent calls for the same URL return a clone of the same underlying
    /// provider — cheap Arc bump, shared connection pool.
    fn get_or_create_trace_provider(&self, rpc_url: &str) -> Result<RootProvider<Ethereum>> {
        {
            let providers = self
                .trace_providers
                .lock()
                .expect("trace_providers mutex poisoned");
            if let Some(p) = providers.get(rpc_url) {
                return Ok(p.clone());
            }
        }
        let url = Url::parse(rpc_url).map_err(|e| anyhow!("Invalid RPC URL: {}", e))?;
        // RootProvider::new_http gives a plain provider without gas/nonce/chain-id
        // fillers, which are unnecessary for debug_traceCall.
        let provider = RootProvider::<Ethereum>::new_http(url);
        {
            let mut providers = self
                .trace_providers
                .lock()
                .expect("trace_providers mutex poisoned");
            providers
                .entry(rpc_url.to_string())
                .or_insert_with(|| provider.clone());
        }
        Ok(provider)
    }

    /// What `rpc_url` has shown about `muxTracer`, shared by every request to it.
    fn mux_support(&self, rpc_url: &str) -> Arc<MuxSupport> {
        let mut support = self.mux_support.lock().expect("mux_support mutex poisoned");
        Arc::clone(support.entry(rpc_url.to_string()).or_default())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .expect("executor cache mutex poisoned")
            .len()
    }

    /// Return a cached executor for `(rpc_url, block_number)`, building one if absent.
    ///
    /// Two concurrent callers that both miss may each call `build()`; the later
    /// `put` overwrites the earlier entry.  Both executors are equivalent, so this
    /// is safe — it only wastes one build in the rare cold-start race.
    ///
    /// Chain ID is fetched at most once per RPC URL across all block numbers.
    pub async fn get_or_build(
        &self,
        rpc_url: &str,
        block_number: u64,
    ) -> Result<Arc<DefaultEvmSketchExecutor>> {
        self.get_or_build_timed(rpc_url, block_number)
            .await
            .map(|(executor, _)| executor)
    }

    /// As [`Self::get_or_build`], also reporting what the lookup cost.
    ///
    /// A hit and a miss differ by an executor build plus, on the first call for an RPC URL, an
    /// `eth_chainId` round-trip — enough that a caller measuring per-phase cost cannot interpret
    /// its own numbers without knowing which happened.
    pub async fn get_or_build_timed(
        &self,
        rpc_url: &str,
        block_number: u64,
    ) -> Result<(Arc<DefaultEvmSketchExecutor>, ExecutorLookup)> {
        let started = Instant::now();
        let key = (rpc_url.to_string(), block_number);
        {
            let mut cache = self.inner.lock().expect("executor cache mutex poisoned");
            if let Some(exec) = cache.get(&key) {
                return Ok((
                    Arc::clone(exec),
                    ExecutorLookup {
                        cache_hit: true,
                        build: started.elapsed(),
                    },
                ));
            }
        }

        let exec = self.build_executor(rpc_url, block_number).await?;
        {
            let mut cache = self.inner.lock().expect("executor cache mutex poisoned");
            cache.put(key, Arc::clone(&exec));
        }
        Ok((
            exec,
            ExecutorLookup {
                cache_hit: false,
                build: started.elapsed(),
            },
        ))
    }
}

impl EvmSketchExecutorCache {
    /// A new executor at `block_number`, bypassing the cache.
    async fn build_executor(
        &self,
        rpc_url: &str,
        block_number: u64,
    ) -> Result<Arc<DefaultEvmSketchExecutor>> {
        let url = Url::parse(rpc_url).map_err(|e| anyhow!("Invalid RPC URL: {}", e))?;
        let chain_id = self.chain_id(rpc_url).await?;
        Ok(Arc::new(
            EvmSketchExecutorBuilder::new()
                .rpc_url(url)
                .with_chain_id(chain_id)
                .at_block(BlockNumberOrTag::Number(block_number))
                .build()
                .await?,
        ))
    }

    /// The chain ID behind `rpc_url`. It is static per network, so it is fetched once per URL and
    /// reused across blocks.
    pub async fn chain_id(&self, rpc_url: &str) -> Result<u64> {
        let cached = self
            .chain_ids
            .lock()
            .expect("chain_id cache mutex poisoned")
            .get(rpc_url)
            .copied();
        if let Some(id) = cached {
            return Ok(id);
        }
        let url = Url::parse(rpc_url).map_err(|e| anyhow!("Invalid RPC URL: {}", e))?;
        let id = RootProvider::<AnyNetwork>::new_http(url)
            .get_chain_id()
            .await
            .map_err(|e| anyhow!("Failed to query eth_chainId: {}", e))?;
        self.chain_ids
            .lock()
            .expect("chain_id cache mutex poisoned")
            .insert(rpc_url.to_string(), id);
        Ok(id)
    }

    /// As [`Self::get_or_build_timed`], but the executor must be anchored at `block_hash`.
    ///
    /// Executors are cached by block number, so after a reorg a cached one can hold the orphaned
    /// block's state. A cached executor at another hash is never served: a fresh one is built at
    /// the block the node has now and replaces it, so lookups by number stop serving a block once
    /// any lookup by hash has seen it orphaned. If the fresh build isn't at `block_hash` either
    /// (`block_hash` was orphaned, or the block moved mid-build), the lookup fails; the cache then
    /// holds the node's current block, never the orphaned one.
    pub async fn get_or_build_at_hash_timed(
        &self,
        rpc_url: &str,
        block_number: u64,
        block_hash: B256,
    ) -> Result<(Arc<DefaultEvmSketchExecutor>, ExecutorLookup)> {
        let started = Instant::now();
        let key = (rpc_url.to_string(), block_number);
        {
            let mut cache = self.inner.lock().expect("executor cache mutex poisoned");
            if let Some(exec) = cache
                .get(&key)
                .filter(|e| e.anchor_block_hash() == block_hash)
            {
                return Ok((
                    Arc::clone(exec),
                    ExecutorLookup {
                        cache_hit: true,
                        build: started.elapsed(),
                    },
                ));
            }
        }
        let exec = self.build_executor(rpc_url, block_number).await?;
        self.inner
            .lock()
            .expect("executor cache mutex poisoned")
            .put(key, Arc::clone(&exec));
        let built_at = exec.anchor_block_hash();
        if built_at != block_hash {
            bail!(
                "block {block_number} is not at {block_hash} (the node has it at {built_at}); \
                 it was reorged out or moved while building its executor"
            );
        }
        Ok((
            exec,
            ExecutorLookup {
                cache_hit: false,
                build: started.elapsed(),
            },
        ))
    }
}

/// What one executor-cache lookup cost.
///
/// Only this crate constructs one, so the field set may grow.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutorLookup {
    /// Whether the executor was already cached, so no build was paid for.
    pub cache_hit: bool,
    /// Time spent in the lookup: near zero on a hit, the executor build on a miss.
    pub build: Duration,
}

/// What one gas estimate cost, split by bottleneck.
///
/// Only this crate constructs one, so the field set may grow.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EstimateTimings {
    /// Time fetching account and slot state up front: one `eth_getProof` per hinted address.
    pub prefetch: Duration,
    /// Time executing the payload under revm.
    pub execute: Duration,
}

// ============================================================================
// Transaction Request Conversion
// ============================================================================

/// Convert an Alloy TransactionRequest to a sp1-cc ContractInput.
///
/// This handles the mapping between the two transaction formats.
pub fn tx_request_to_contract_input(tx_request: &TransactionRequest) -> Result<ContractInput> {
    let contract_address = match tx_request.to {
        Some(TxKind::Call(addr)) => addr,
        Some(TxKind::Create) => Address::ZERO,
        None => return Err(anyhow!("Transaction must have a 'to' address")),
    };

    let caller_address = tx_request.from.unwrap_or_default();
    let calldata = tx_request.input.input().cloned().unwrap_or_default();

    let contract_calldata = match tx_request.to {
        Some(TxKind::Create) => ContractCalldata::Create(calldata),
        _ => ContractCalldata::Call(calldata),
    };

    Ok(ContractInput {
        contract_address,
        caller_address,
        calldata: contract_calldata,
    })
}

// ============================================================================
// EvmSketch Executor
// ============================================================================

/// A wrapper around EvmSketch that provides gas estimation capabilities.
///
/// This executor fetches blockchain state from an RPC endpoint and can
/// inject and execute the StateChangeHandlerGasEstimator contract to
/// measure gas costs for state updates.
pub struct EvmSketchExecutor<P, PT> {
    /// The underlying EvmSketch instance
    pub sketch: EvmSketch<P, PT>,
    /// The chain ID detected from the RPC at build time.
    pub chain_id: u64,
    /// The EVM spec (hardfork) for the anchored block, computed once at build
    /// time from the chain's hardfork schedule and the anchor header.
    pub spec: SpecId,
}

/// Builder for EvmSketchExecutor
#[derive(Default)]
pub struct EvmSketchExecutorBuilder {
    rpc_url: Option<Url>,
    block: BlockNumberOrTag,
    chain_id: Option<u64>,
}

impl EvmSketchExecutorBuilder {
    /// Create a new builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the RPC URL for fetching blockchain state.
    pub fn rpc_url(mut self, url: Url) -> Self {
        self.rpc_url = Some(url);
        self
    }

    /// Set the block number to execute at. Defaults to latest.
    pub fn at_block(mut self, block: BlockNumberOrTag) -> Self {
        self.block = block;
        self
    }

    /// Supply a pre-fetched chain ID, skipping the `eth_chainId` probe in `build`.
    ///
    /// Use this when the chain ID is already known (e.g. cached from a prior
    /// call) to avoid an extra round-trip per executor build.
    pub fn with_chain_id(mut self, chain_id: u64) -> Self {
        self.chain_id = Some(chain_id);
        self
    }

    /// Build the EvmSketchExecutor.
    ///
    /// Queries `eth_chainId` from the RPC if not already supplied via
    /// [`with_chain_id`](Self::with_chain_id), then selects the matching `Genesis`
    /// and hardfork schedule. Errors on unsupported chains: silently defaulting
    /// to mainnet when pointed at a different network would yield wrong hardfork
    /// activation and corrupt gas estimation.
    pub async fn build(self) -> Result<DefaultEvmSketchExecutor> {
        let rpc_url = self.rpc_url.ok_or_else(|| anyhow!("RPC URL is required"))?;

        let chain_id = match self.chain_id {
            Some(id) => id,
            None => RootProvider::<AnyNetwork>::new_http(rpc_url.clone())
                .get_chain_id()
                .await
                .map_err(|e| anyhow!("Failed to query eth_chainId: {}", e))?,
        };
        let (genesis, hardforks) = chain_id_to_genesis_and_spec(chain_id)?;

        let sketch = EvmSketch::builder()
            .at_block(self.block)
            .el_rpc_url(rpc_url)
            .with_genesis(genesis)
            .without_state_root_seed()
            .build()
            .await
            .map_err(|e| anyhow!("Failed to build EvmSketch: {}", e))?;

        let header = sketch.anchor.header();
        let spec = alloy_evm::spec(&hardforks, header);
        warn_if_unsupported_hardfork(chain_id, &hardforks, header.timestamp);

        Ok(EvmSketchExecutor {
            sketch,
            chain_id,
            spec,
        })
    }
}

impl DefaultEvmSketchExecutor {
    /// Estimate gas for executing a set of state updates using pre-built calldata.
    ///
    /// Delegates to the shared gas-analyzer-estimator crate which uses revm directly.
    ///
    /// Storage is read at `block_number - 1` via `SimpleRpcDb`, matching the
    /// other estimation entry points. Anchoring to `block_number` itself
    /// returns post-block state from `eth_getStorageAt` — the analyzed tx
    /// would observe its own writes already applied.
    pub fn estimate_state_changes_gas_raw(
        &self,
        contract_address: Address,
        caller_address: Address,
        calldata: Bytes,
        gas_price: u128,
    ) -> Result<u64> {
        let state_block = self.anchor_block_number().saturating_sub(1);
        let simple_db = SimpleRpcDb::new(self.sketch.provider.clone(), state_block);
        let mut cache_db = CacheDB::new(simple_db);
        let mut sim_env = self.sim_env();
        sim_env.gas_price = gas_price;
        gas_analyzer_estimator::estimate_gas_raw(
            &mut cache_db,
            contract_address,
            caller_address,
            calldata,
            &sim_env,
        )
    }

    /// Estimate gas for a set of state updates at the anchor block.
    ///
    /// Constructs a fresh `CacheDB` backed by `SimpleRpcDb` at `block_number - 1`
    /// (pre-block state) so each call is independent of any prior estimation on
    /// this executor.
    pub fn estimate_state_changes_gas(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[gas_analyzer_core::StateUpdate],
    ) -> Result<u64> {
        let state_block = self.anchor_block_number().saturating_sub(1);
        let simple_db = SimpleRpcDb::new(self.sketch.provider.clone(), state_block);
        let mut cache_db = CacheDB::new(simple_db);
        let sim_env = self.sim_env();
        gas_analyzer_estimator::estimate_state_changes_gas(
            &mut cache_db,
            contract_address,
            caller_address,
            state_updates,
            &sim_env,
        )
    }

    /// Estimate gas for a set of state updates, prefetching storage slots first.
    ///
    /// Like `estimate_state_changes_gas` but accepts a map of `address →
    /// storage keys` sourced from the transaction's EIP-2930 access list (or
    /// any other prior knowledge). Before EVM execution begins, each address
    /// in `storage_hints` is fetched via a single `eth_getProof` call that
    /// returns both account metadata and the listed slot values, eliminating
    /// the per-slot `eth_getStorageAt` round-trips for those keys.
    ///
    /// Cold-miss slots not present in `storage_hints` still fall back to
    /// `eth_getStorageAt` during execution — an incomplete hint set is safe.
    ///
    /// `value` is the `msg.value` of the call the state updates were extracted from; see
    /// [`Self::estimate_state_changes_gas_with_hints_timed`].
    pub async fn estimate_state_changes_gas_with_hints(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[gas_analyzer_core::StateUpdate],
        storage_hints: &HashMap<Address, Vec<B256>>,
        value: U256,
    ) -> Result<u64> {
        self.estimate_state_changes_gas_with_hints_timed(
            contract_address,
            caller_address,
            state_updates,
            storage_hints,
            value,
        )
        .await
        .map(|(gas, _)| gas)
    }

    /// As [`Self::estimate_state_changes_gas_with_hints`], also reporting the prefetch and
    /// execution costs separately.
    ///
    /// The two are very different work behind one `await`: the prefetch is network round-trips,
    /// while the execution is local revm plus whatever cold-miss reads the hints failed to cover.
    /// A caller deciding between more bandwidth and more cores needs them apart.
    ///
    /// `value` is the `msg.value` of the call the state updates were extracted from. It is sent
    /// with the replay, as in [`Self::estimate_state_changes_gas_with_preceding`], so a payload
    /// whose updates spend or check the ETH that call brought in prices as it will land instead of
    /// reverting for want of it.
    ///
    /// State is read at the anchor block itself, the state `debug_traceCall` at that block ran on,
    /// so the observations the program pins hold against it.
    pub async fn estimate_state_changes_gas_with_hints_timed(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[gas_analyzer_core::StateUpdate],
        storage_hints: &HashMap<Address, Vec<B256>>,
        value: U256,
    ) -> Result<(u64, EstimateTimings)> {
        // The state the signed path's trace ran on: `debug_traceCall` at the anchor runs after
        // its block, so the program, its pins and this estimate all see the same world. (The
        // historical-transaction estimators read the block before, so a mined transaction doesn't
        // see its own writes.)
        let state_block = self.anchor_block_number();
        let simple_db = SimpleRpcDb::new(self.sketch.provider.clone(), state_block);
        let mut cache_db = CacheDB::new(simple_db);

        let prefetch_started = Instant::now();
        prefetch_slots_into_cache(&mut cache_db, storage_hints)
            .await
            .context("storage slot prefetch failed")?;
        let prefetch = prefetch_started.elapsed();

        // The state the trace ran on, so every pin the program carries has to hold.
        let sim_env = SimEnvOpts {
            value,
            verify_observations: true,
            ..self.sim_env()
        };
        let execute_started = Instant::now();
        let gas = gas_analyzer_estimator::estimate_state_changes_gas(
            &mut cache_db,
            contract_address,
            caller_address,
            state_updates,
            &sim_env,
        )?;
        Ok((
            gas,
            EstimateTimings {
                prefetch,
                execute: execute_started.elapsed(),
            },
        ))
    }

    /// Like [`Self::estimate_state_changes_gas_with_hints_timed`] for a nested tree: the frames
    /// run in execution order on one state (see [`gas_analyzer_estimator::estimate_frame_tree_gas`]),
    /// returning each frame's gas in frame order. `value` is the root call's `msg.value`.
    pub async fn estimate_frame_tree_gas_with_hints_timed(
        &self,
        frames: &[FrameProgram],
        caller_address: Address,
        storage_hints: &HashMap<Address, Vec<B256>>,
        value: U256,
    ) -> Result<(Vec<u64>, EstimateTimings)> {
        // The state the signed path's trace ran on: `debug_traceCall` at the anchor runs after
        // its block, so the program, its pins and this estimate all see the same world. (The
        // historical-transaction estimators read the block before, so a mined transaction doesn't
        // see its own writes.)
        let state_block = self.anchor_block_number();
        let simple_db = SimpleRpcDb::new(self.sketch.provider.clone(), state_block);
        let mut cache_db = CacheDB::new(simple_db);

        let prefetch_started = Instant::now();
        prefetch_slots_into_cache(&mut cache_db, storage_hints)
            .await
            .context("storage slot prefetch failed")?;
        let prefetch = prefetch_started.elapsed();

        // The state the trace ran on, so every pin the program carries has to hold.
        let sim_env = SimEnvOpts {
            value,
            verify_observations: true,
            ..self.sim_env()
        };
        let execute_started = Instant::now();
        let frame_gas = gas_analyzer_estimator::estimate_frame_tree_gas(
            &mut cache_db,
            frames,
            caller_address,
            value,
            &sim_env,
        )?;
        Ok((
            frame_gas,
            EstimateTimings {
                prefetch,
                execute: execute_started.elapsed(),
            },
        ))
    }

    /// Build a `SimEnv` from the anchored block header.
    ///
    /// `gas_price` defaults to 0 since it is a transaction-level field;
    /// callers with access to the original transaction can override it.
    /// `basefee` comes from the header (0 for pre-EIP-1559 blocks).
    /// `spec` is the pre-computed `SpecId` stored at build time;
    /// `difficulty` carries the legacy PoW value (zero post-Merge).
    /// `verify_observations` is off: the signed-path estimators, which read the state the trace
    /// ran on, turn it on, and [`MidBlockState`] tries it first.
    pub fn sim_env(&self) -> SimEnvOpts {
        let header = self.sketch.anchor.header();
        SimEnvOpts {
            number: header.number,
            timestamp: header.timestamp,
            gas_limit: header.gas_limit,
            coinbase: header.beneficiary,
            prevrandao: header.mix_hash,
            gas_price: 0,
            basefee: header.base_fee_per_gas.unwrap_or(0),
            difficulty: header.difficulty,
            spec: self.spec,
            chain_id: self.chain_id,
            value: U256::ZERO,
            verify_observations: false,
        }
    }

    /// Returns the chain ID detected from the RPC at build time.
    pub fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// Get the block hash that the executor is anchored to.
    pub fn anchor_block_hash(&self) -> B256 {
        self.sketch.anchor.resolve().hash
    }

    /// Get the block number that the executor is anchored to.
    pub fn anchor_block_number(&self) -> u64 {
        self.sketch.anchor.header().number
    }
}

// ============================================================================
// GasKiller Implementation
// ============================================================================

/// Type alias for the default EvmSketch-based GasKiller
pub type GasKillerEvmSketchDefault = GasKillerEvmSketch<
    alloy_provider::RootProvider<alloy_provider::network::AnyNetwork>,
    EthPrimitives,
>;

/// Builder for GasKillerEvmSketch
pub struct GasKillerEvmSketchBuilder {
    rpc_url: Url,
    block: BlockNumberOrTag,
}

impl GasKillerEvmSketchBuilder {
    /// Create a new builder with the required RPC URL.
    pub fn new(rpc_url: Url) -> Self {
        Self {
            rpc_url,
            block: BlockNumberOrTag::Latest,
        }
    }

    /// Set the block to execute at.
    pub fn at_block(mut self, block: BlockNumberOrTag) -> Self {
        self.block = block;
        self
    }

    /// Build the GasKillerEvmSketch instance.
    #[tracing::instrument(name = "evmsketch.build", skip(self), fields(block_number = %self.block))]
    pub async fn build(self) -> Result<GasKillerEvmSketchDefault> {
        let executor = EvmSketchExecutorBuilder::new()
            .rpc_url(self.rpc_url)
            .at_block(self.block)
            .build()
            .await?;

        Ok(GasKillerEvmSketch { executor })
    }
}

/// EvmSketch-based GasKiller for gas estimation.
///
/// This implementation uses sp1-contract-call's EvmSketch to simulate
/// StateChangeHandler execution against RPC-backed state.
pub struct GasKillerEvmSketch<P, PT> {
    executor: EvmSketchExecutor<P, PT>,
}

impl GasKillerEvmSketchDefault {
    /// Create a new builder for GasKillerEvmSketch.
    pub fn builder(rpc_url: Url) -> GasKillerEvmSketchBuilder {
        GasKillerEvmSketchBuilder::new(rpc_url)
    }

    /// Estimate gas for state changes by actually executing them.
    ///
    /// Delegates to the shared gas-analyzer-estimator crate using a `SimpleRpcDb`
    /// backed by standard RPC calls (`eth_getStorageAt`, `eth_getBalance`, etc.)
    /// instead of sp1-cc's `BasicRpcDb` which requires `eth_getProof`. This avoids
    /// the "proof window" limitation on Reth and other nodes.
    #[tracing::instrument(name = "evmsketch.estimate", skip_all, fields(block_number = self.executor.anchor_block_number(), state_update_count = state_updates.len()))]
    pub fn estimate_state_changes_gas(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[StateUpdate],
    ) -> Result<u64> {
        // Use block_number - 1 (pre-transaction state), matching the Anvil path.
        let state_block = self.executor.anchor_block_number().saturating_sub(1);
        let simple_db = SimpleRpcDb::new(self.executor.sketch.provider.clone(), state_block);
        let reads = std::sync::Arc::new(read_cache::ReadCache::new(simple_db));
        // Priced as `estimate_state_changes_gas_with_preceding` prices it, so the two agree for a
        // transaction first in its block.
        verified_then_unpinned(&self.executor.sim_env(), |sim_env| {
            gas_analyzer_estimator::estimate_state_changes_gas(
                &mut CacheDB::new(std::sync::Arc::clone(&reads)),
                contract_address,
                caller_address,
                state_updates,
                sim_env,
            )
        })
    }

    /// Estimate gas for state changes, replaying preceding transactions first.
    ///
    /// Replays all preceding transactions to bring the state to the correct mid-block point, then
    /// runs gas estimation on that state. This ensures the simulation sees the same state the
    /// original transaction executed against. To keep the replayed state, e.g. to trace a failed
    /// estimate, use [`Self::mid_block_state`].
    ///
    /// If `preceding_txs` is empty (first-in-block), this behaves identically
    /// to `estimate_state_changes_gas`.
    pub fn estimate_state_changes_gas_with_preceding(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[StateUpdate],
        preceding_txs: &[PrecedingTx],
        original: OriginalTx,
    ) -> Result<u64> {
        self.mid_block_state(preceding_txs, original)?
            .estimate_state_changes_gas(contract_address, caller_address, state_updates)
    }

    /// Replay `preceding_txs` once, for any number of estimates (and traced re-runs of failed
    /// ones) against the state they leave.
    pub fn mid_block_state(
        &self,
        preceding_txs: &[PrecedingTx],
        original: OriginalTx,
    ) -> Result<MidBlockState> {
        let (db, sim_env) = self.state_after_preceding(preceding_txs, original)?;
        Ok(MidBlockState {
            db: std::sync::Arc::new(db),
            sim_env,
        })
    }

    /// The mid-block state `preceding_txs` leave, and the environment `original` ran in.
    fn state_after_preceding(
        &self,
        preceding_txs: &[PrecedingTx],
        original: OriginalTx,
    ) -> Result<(CacheDB<SimpleRpcDb>, SimEnvOpts)> {
        // Source storage from block N-1 (pre-block state). Anchoring to
        // `block_number` itself makes RPC reads return state at the *end* of
        // block N — after every tx in that block (including the one we're
        // analyzing) has already been applied. `replay_preceding_transactions`
        // would then re-apply txs `[0..tx_index)` on top of post-block state,
        // compounding the error.
        //
        // Reading from N-1 puts the DB in the correct pre-block state, and
        // the subsequent replay brings it to the right mid-block point.
        //
        // The most visible failure mode is any replayed call whose logic
        // depends on state mutated earlier in the same block — e.g. an
        // EIP-2612 `permit` whose nonce was already consumed by the original
        // tx, causing signature recovery to mismatch and the call to revert
        // with "invalid signature".
        let state_block = self.executor.anchor_block_number().saturating_sub(1);
        let simple_db = SimpleRpcDb::new(self.executor.sketch.provider.clone(), state_block);
        let mut cache_db = CacheDB::new(simple_db);
        let sim_env = SimEnvOpts {
            value: original.value,
            gas_price: original.gas_price,
            ..self.executor.sim_env()
        };

        if !preceding_txs.is_empty() {
            // Prefetch storage slots declared in preceding-tx access lists so
            // that replay_preceding_transactions reads from the in-process cache
            // instead of issuing per-slot eth_getStorageAt calls.
            let mut hints: HashMap<Address, Vec<B256>> = HashMap::new();
            for tx in preceding_txs {
                for item in tx.access_list.iter() {
                    if !item.storage_keys.is_empty() {
                        hints
                            .entry(item.address)
                            .or_default()
                            .extend(item.storage_keys.iter().copied());
                    }
                }
            }

            if !hints.is_empty() {
                let handle = tokio::runtime::Handle::try_current()
                    .context("no tokio runtime for storage prefetch")?;
                tokio::task::block_in_place(|| {
                    handle.block_on(prefetch_slots_into_cache(&mut cache_db, &hints))
                })
                .context("prefetch storage slots for preceding txs")?;
            }

            gas_analyzer_estimator::replay_preceding_transactions(
                &mut cache_db,
                preceding_txs,
                &sim_env,
            )?;
        }
        Ok((cache_db, sim_env))
    }

    /// Estimate gas using a fallback heuristic based on the original transaction trace.
    ///
    /// `status` must be `receipt.status()` for `tx_hash`. Pass the already-fetched
    /// receipt's status to avoid an extra `eth_getTransactionReceipt` round-trip.
    /// Extracts operations (SSTORE, LOG, CALL) from the trace and applies heuristic costs.
    pub async fn estimate_gas_from_trace<P: Provider + DebugApi>(
        &self,
        provider: &P,
        tx_hash: alloy::primitives::FixedBytes<32>,
        status: bool,
    ) -> Result<u64> {
        use gas_analyzer_rpc::get_tx_trace;

        let trace = get_tx_trace(provider, tx_hash, status).await?;
        let operations = extract_operation_counts_from_trace(&trace);
        Ok(estimate_gas_from_operations(&operations))
    }

    /// Get the block number the executor is anchored to.
    pub fn anchor_block_number(&self) -> u64 {
        self.executor.anchor_block_number()
    }

    /// Get the block hash the executor is anchored to.
    pub fn anchor_block_hash(&self) -> B256 {
        self.executor.anchor_block_hash()
    }
}

// ============================================================================
// call_to_encoded_state_updates_with_evmsketch
// ============================================================================

/// Derive prefetch hints from a set of state updates.
///
/// - `Store`: the slot is at `contract_address`; batching all slots into one
///   `eth_getProof` call returns every value in a single round-trip.
/// - `Call`: the target address will be loaded by revm; an empty key list
///   prefetches just account info (balance/nonce/code), eliminating one
///   blocking `basic_ref` call during gas estimation.
/// - `Log*`: carry no addressable state and produce no hints.
fn hints_from_state_updates(
    contract_address: Address,
    state_updates: &[StateUpdate],
) -> HashMap<Address, Vec<B256>> {
    let mut hints: HashMap<Address, Vec<B256>> = HashMap::new();
    // Always prefetch contract_address account info even if there are no Store updates.
    hints.entry(contract_address).or_default();
    for update in state_updates {
        match update {
            StateUpdate::Store(s) => {
                hints.entry(contract_address).or_default().push(s.slot);
            }
            StateUpdate::Call(c) => {
                hints.entry(c.target).or_default();
            }
            _ => {}
        }
    }
    hints
}

/// How the target's storage mutations are laid out in the emitted update program.
///
/// This selects the *signed representation*, not merely how the program is obtained: the encoded
/// updates are hashed into the task digest every validator recomputes and must match. Two encodings
/// can reproduce the same final state and still commit to different bytes, so the choice is
/// consensus-critical — a deployment must run one encoding fleet-wide and roll changes out atomically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateEncoding {
    /// Legacy: raw depth-1 `SSTORE`s in trace order; nested writes are dropped and
    /// left to replay natively inside their emitted `CALL`. No guarantee about the
    /// storage an external (re-entrant) call observes mid-program, and reverted
    /// `DELEGATECALL` writes can leak in.
    #[default]
    Legacy,
    /// Canonical checkpointing: before every emitted external `CALL`/`CREATE` the
    /// program brings the target's storage to the exact image native execution had
    /// at that point, and a final slice re-asserts the canonical end state. A
    /// re-entrant call therefore observes canonical storage, and the committed
    /// final state is correct even if a re-entrant replay diverged. See
    /// [`gas_analyzer_core::compute_state_updates_canonical`].
    Canonical,
    /// The target's **net** storage diff (one slot-sorted store per changed slot) plus its logs,
    /// read from `prestateTracer` + `callTracer` instead of a struct-log trace. Costs
    /// `O(changed slots)` rather than `O(execution steps)`, which is what makes heavy-compute
    /// tracked functions — whose struct-log trace times out the node — extractable at all. See
    /// [`gas_analyzer_core::prestate`].
    ///
    /// The net form is only defined for calls that make no regular `CALL`, `CREATE`, or
    /// `SELFDESTRUCT` at target depth: with external code running mid-program there is no single
    /// end-state image to commit to. [`gas_analyzer_core::classify_prestate_eligibility`] decides
    /// this from the call tree and the diff, so every prover reaches the same verdict for a given
    /// call; the ones it rejects are encoded as [`Self::Canonical`].
    ///
    /// Byte-different from both other encodings for the same call, deliberately: repeated writes to
    /// one slot collapse to a single store, and a slot written back to its original value produces
    /// none. That is why it is a distinct encoding rather than an optimisation applied under the
    /// others — mixing the two representations across a fleet forks the digest.
    PrestateNet,
}

/// The struct-log extractor that produces the signed program when the prestate net form is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StructLogEncoder {
    Legacy,
    Canonical,
}

/// The analyzed transaction's own fields a historical replay mirrors, so code that reads
/// `msg.value` or `tx.gasprice` sees what it saw on-chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OriginalTx {
    pub value: U256,
    /// Effective per-gas price, as in the receipt's `effective_gas_price`.
    pub gas_price: u128,
}

/// What settling a historical transaction as a nested tree would have cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameTreeGas {
    /// Measured gas to apply each frame's own program, in frame order, with the tree run in
    /// execution order (see [`gas_analyzer_estimator::estimate_frame_tree_gas`]).
    pub frame_gas: Vec<u64>,
    /// The tree in one transaction: see [`frame_tree_total`].
    pub total: u64,
}

impl GasKillerEvmSketchDefault {
    /// Prices `frames` (root first) against the mid-block state `preceding_txs` leave: see
    /// [`MidBlockState::estimate_frame_tree_gas`].
    pub fn estimate_frame_tree_gas_with_preceding(
        &self,
        frames: &[FrameProgram],
        sender: Address,
        preceding_txs: &[PrecedingTx],
        original: OriginalTx,
        cost: &NestingCostModel,
    ) -> Result<FrameTreeGas> {
        self.mid_block_state(preceding_txs, original)?
            .estimate_frame_tree_gas(frames, sender, cost)
    }
}

/// The state the transactions before the analyzed one leave, and the environment it ran in.
///
/// Built once by [`GasKillerEvmSketchDefault::mid_block_state`]. Every run here works on its own
/// layer over it, so runs never see each other's writes, and a failed estimate can be re-run under
/// a tracer without replaying the block again.
pub struct MidBlockState {
    /// Shared, not borrowed, so a layer over it is `'static` as revm's inspectors need.
    db: std::sync::Arc<CacheDB<SimpleRpcDb>>,
    sim_env: SimEnvOpts,
}

/// Price a historical program with `run`: with its checks first, as settlement runs them, so its
/// reads share one transaction and a slot or account the first warms is warm for the rest.
///
/// The state should be the one the trace ran on, but nothing guarantees it, so if the verified run
/// fails, the program is priced unpinned on `sim_env` instead, each read measured on its own (see
/// [`SimEnvOpts::verify_observations`]). That run gets another chance after any failure, not only
/// a pin that doesn't hold: unpinned, the program also has its value calls funded, which a state
/// that moved ETH mid-transaction needs. Callers run both over one [`read_cache::ReadCache`], so
/// the fallback fetches nothing the verified run already did.
fn verified_then_unpinned<T>(
    sim_env: &SimEnvOpts,
    run: impl Fn(&SimEnvOpts) -> Result<T>,
) -> Result<T> {
    let verified = SimEnvOpts {
        verify_observations: true,
        ..sim_env.clone()
    };
    run(&verified).or_else(|error| {
        tracing::debug!(%error, "the verified estimate failed; pricing the reads one by one");
        run(sim_env)
    })
}

impl MidBlockState {
    /// A fresh layer for one run.
    fn layer(&self) -> CacheDB<std::sync::Arc<CacheDB<SimpleRpcDb>>> {
        CacheDB::new(std::sync::Arc::clone(&self.db))
    }

    /// The replayed state's reads, to share between the runs of one estimate.
    fn shared_reads(
        &self,
    ) -> std::sync::Arc<read_cache::ReadCache<std::sync::Arc<CacheDB<SimpleRpcDb>>>> {
        std::sync::Arc::new(read_cache::ReadCache::new(std::sync::Arc::clone(&self.db)))
    }

    /// Gas to apply the flat program `state_updates` from `contract_address`: see
    /// [`gas_analyzer_estimator::estimate_state_changes_gas`].
    ///
    /// The program runs with its checks first, falling back to pricing them unpinned (see
    /// [`verified_then_unpinned`]).
    pub fn estimate_state_changes_gas(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[StateUpdate],
    ) -> Result<u64> {
        let reads = self.shared_reads();
        verified_then_unpinned(&self.sim_env, |sim_env| {
            gas_analyzer_estimator::estimate_state_changes_gas(
                &mut CacheDB::new(std::sync::Arc::clone(&reads)),
                contract_address,
                caller_address,
                state_updates,
                sim_env,
            )
        })
    }

    /// The call tree of the transaction [`Self::estimate_state_changes_gas`] runs, e.g. to find
    /// the CALL behind a `RevertingContext` with [`revert_trace::render_failed_call`].
    pub fn trace_state_changes(
        &self,
        contract_address: Address,
        caller_address: Address,
        state_updates: &[StateUpdate],
    ) -> Result<revm_inspectors::tracing::CallTraceArena> {
        let (_, inspector) = gas_analyzer_estimator::inspect_state_changes(
            &mut self.layer(),
            contract_address,
            caller_address,
            state_updates,
            &self.sim_env,
            revert_trace::tracer(),
        )?;
        Ok(inspector.into_traces())
    }

    /// Prices `frames` (root first) the way [`call_to_frame_tree_with_evmsketch`] prices a live
    /// tree: the frames run in execution order on one state, and the per-frame nesting overhead is
    /// added for every frame past the root. Each frame runs with its checks first, falling back to
    /// pricing them unpinned, as [`Self::estimate_state_changes_gas`] does.
    pub fn estimate_frame_tree_gas(
        &self,
        frames: &[FrameProgram],
        sender: Address,
        cost: &NestingCostModel,
    ) -> Result<FrameTreeGas> {
        let reads = self.shared_reads();
        let frame_gas = verified_then_unpinned(&self.sim_env, |sim_env| {
            gas_analyzer_estimator::estimate_frame_tree_gas(
                &mut CacheDB::new(std::sync::Arc::clone(&reads)),
                frames,
                sender,
                self.sim_env.value,
                sim_env,
            )
        })?;
        let total = frame_tree_total(&frame_gas, cost);
        Ok(FrameTreeGas { frame_gas, total })
    }

    /// The call tree of the piece that failed when [`Self::estimate_frame_tree_gas`] ran
    /// `frames`, or `None` if no piece failed.
    pub fn trace_frame_tree_failure(
        &self,
        frames: &[FrameProgram],
        sender: Address,
    ) -> Option<revm_inspectors::tracing::CallTraceArena> {
        gas_analyzer_estimator::inspect_frame_tree_failure(
            &mut self.layer(),
            frames,
            sender,
            self.sim_env.value,
            &self.sim_env,
            revert_trace::tracer,
        )
        .map(|inspector| inspector.into_traces())
    }
}

impl StateEncoding {
    /// Whether this encoding signs the prestate net form for the calls that admit it.
    fn signs_prestate_net(self) -> bool {
        matches!(self, Self::PrestateNet)
    }

    /// The struct-log extractor backing this encoding. For [`Self::PrestateNet`] it produces the
    /// program for calls the net form cannot represent; pairing with [`Self::Canonical`] keeps both
    /// of its representations revert-aware and slot-sorted.
    fn struct_log_encoder(self) -> StructLogEncoder {
        match self {
            Self::Legacy => StructLogEncoder::Legacy,
            Self::Canonical | Self::PrestateNet => StructLogEncoder::Canonical,
        }
    }
}

/// Which extractor produced the state-update program.
///
/// The distinction is a cost distinction, not just a representation one: the net form reads two
/// cheap tracers and never fetches a struct-log trace, while the struct-log path fetches a trace
/// whose size grows with execution steps and then parses every one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extraction {
    /// The prestate tracers produced the program. No struct-log trace was fetched or parsed.
    PrestateNet,
    /// Struct logs produced the program, and no net form was attempted.
    StructLog,
    /// The net form was attempted, could not represent the call, and the struct-log extractor
    /// produced the program — so this run paid for both.
    PrestateFallback,
}

impl Extraction {
    /// Stable lowercase name, for span fields and metric labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrestateNet => "prestate_net",
            Self::StructLog => "struct_log",
            Self::PrestateFallback => "prestate_fallback",
        }
    }
}

/// Wall-clock cost of each phase of one encode run.
///
/// Split this way because the phases have different bottlenecks and different fixes: the fetch
/// phases are network plus *remote* node CPU, while the parse and estimate phases are local CPU
/// with no yield points. Knowing which dominates for a given workload decides whether to buy
/// bandwidth or cores.
///
/// **`trace_fetch` and `executor_build` overlap and must never be summed.** They are the two
/// branches of one `tokio::try_join!`, so on a cache miss the build hides behind the fetch and
/// the elapsed time of the pair is roughly the larger of the two, not the total. Every other
/// pair is sequential and may be added.
///
/// Deliberately exhaustive, unlike the structs that carry it: consumers build one to exercise
/// their own reporting, and a new phase here means a new series they have to decide how to
/// publish. A compile error is the right way to tell them; silently defaulting a phase to zero
/// would leave real cost unattributed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodePhaseTimings {
    /// Time awaiting trace RPCs: `debug_traceCall` on the struct-log path, or the two cheap
    /// tracers on the prestate path. Network plus remote node CPU. On
    /// [`Extraction::PrestateFallback`] this covers both, because both were paid.
    pub trace_fetch: Duration,
    /// Time turning struct logs into state updates: local CPU, `O(execution steps)`. Zero on
    /// [`Extraction::PrestateNet`], which never fetches a struct-log trace.
    pub parse: Duration,
    /// Time building the revm executor. Near zero when `executor_cache_hit` is set.
    pub executor_build: Duration,
    /// Time prefetching account and slot state for the gas estimate: one `eth_getProof` per
    /// hinted address.
    pub prefetch: Duration,
    /// Time executing the payload under revm to price it: local CPU, plus any cold-miss state
    /// reads the prefetch did not cover.
    pub revm_estimate: Duration,
}

/// What a signed transition commits about the call it was traced from: the preimage of
/// solidity-sdk's `TransitionDigest.inputsHash`, plus the selector and `msg.value` the digest
/// binds beside it, and the chain it ran on. A challenger re-executes a disputed transition from
/// these, and `GasKillerSlasher` opens the commitment with them.
///
/// Only this crate constructs one, so the field set may grow.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TracedInputs {
    /// The request's sender (`from`).
    pub caller: Address,
    /// The request's calldata, which opening the commitment needs in full; it commits to
    /// [`Self::calldata_hash`].
    pub calldata: Bytes,
    /// The call's `targetFunction`: its calldata's first four bytes, or zero for shorter
    /// calldata ([`gas_analyzer_core::nested::root_selector`]).
    pub selector: FixedBytes<4>,
    /// The `msg.value` the call was traced with.
    pub value: U256,
    /// The chain the call was traced on, which the signed leaves name.
    pub chain_id: u64,
    /// The number of the block whose state the call was traced against.
    pub anchor_block_number: u64,
    /// The hash of that block, which the call was traced at.
    pub anchor_block_hash: B256,
    /// The transaction gas limit the call was traced under, never zero; see
    /// [`call_to_encoded_state_updates_with_evmsketch_profiled`] for how it is resolved. It is set
    /// on the traced request, so the node can't substitute its own default for it.
    pub gas_limit: u64,
    /// The block gas limit the call was traced under: the profile's pinned override, or zero for
    /// the anchor block's own, which its hash already fixes.
    pub block_gas_limit: u64,
    /// The request's EIP-7702 authorization list, in signed order.
    pub authorizations: Vec<gas_analyzer_core::nested::Authorization>,
}

impl TracedInputs {
    /// `keccak256` of the calldata, as the commitment binds it.
    pub fn calldata_hash(&self) -> B256 {
        keccak256(&self.calldata)
    }

    /// The commitment the quorum signs, `TransitionDigest.inputsHash`. It omits some request
    /// fields the trace can depend on; see [`gas_analyzer_core::nested::inputs_hash`].
    pub fn inputs_hash(&self) -> B256 {
        gas_analyzer_core::nested::inputs_hash(
            self.caller,
            self.anchor_block_number,
            self.anchor_block_hash,
            self.calldata_hash(),
            self.gas_limit,
            self.block_gas_limit,
            gas_analyzer_core::nested::authorizations_hash(&self.authorizations),
        )
    }
}

/// The [`TracedInputs`] a call that failed in the EVM was traced under, attached as context to
/// the [`EvmFailure`] the encode entry points return for it.
///
/// A failed call has no program to sign, so whoever checks a refusal (an operator declining a
/// round, a challenger convicting signers of one) needs to know the failure was observed under the
/// inputs in question: the anchor block's hash and the gas the call ran with. An endpoint that
/// reorged or switched backends between resolving the anchor and tracing could otherwise report a
/// failure from some other state.
///
/// The error still downcasts to [`EvmFailure`]; [`failed_trace_inputs`] reads this context back.
#[derive(Debug, Clone)]
pub struct FailedTrace {
    pub inputs: TracedInputs,
    failure: EvmFailure,
}

impl std::fmt::Display for FailedTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (traced at block {} {} under gas {})",
            self.failure,
            self.inputs.anchor_block_number,
            self.inputs.anchor_block_hash,
            self.inputs.gas_limit
        )
    }
}

/// The inputs `error`'s EVM failure was traced under, when it is one an encode entry point
/// returned. `None` for any other error, including an [`EvmFailure`] raised without them.
pub fn failed_trace_inputs(error: &anyhow::Error) -> Option<&TracedInputs> {
    error
        .downcast_ref::<FailedTrace>()
        .map(|failed| &failed.inputs)
}

/// Attach `inputs` to `error` when it is an [`EvmFailure`]; any other error is returned as is.
fn with_failed_inputs(error: anyhow::Error, inputs: &TracedInputs) -> anyhow::Error {
    match error.downcast_ref::<EvmFailure>() {
        Some(failure) if error.downcast_ref::<FailedTrace>().is_none() => {
            let failure = failure.clone();
            error.context(FailedTrace {
                inputs: inputs.clone(),
                failure,
            })
        }
        _ => error,
    }
}

/// Resolve what a signed transition commits about `tx_request`, and pin the request's gas to it.
/// See [`call_to_encoded_state_updates_with_evmsketch_profiled`] for the rules.
async fn resolve_traced_inputs(
    cache: &EvmSketchExecutorCache,
    rpc_url: &str,
    provider: &RootProvider<Ethereum>,
    tx_request: &mut TransactionRequest,
    block_number: u64,
    profile: SimProfile,
) -> Result<TracedInputs> {
    let caller = tx_request.from.ok_or_else(|| {
        anyhow!("a signed transition commits to its caller; the request must set 'from'")
    })?;
    let calldata = tx_request.input.input().cloned().unwrap_or_default();
    let selector = gas_analyzer_core::nested::root_selector(&calldata);
    let chain_id = cache.chain_id(rpc_url).await?;
    let authorizations = tx_request
        .authorization_list
        .iter()
        .flatten()
        .map(|auth| gas_analyzer_core::nested::Authorization {
            chainId: auth.chain_id,
            delegate: auth.address,
            nonce: auth.nonce,
            yParity: auth.y_parity(),
            r: auth.r(),
            s: auth.s(),
        })
        .collect();
    let anchor = provider
        .get_block_by_number(BlockNumberOrTag::Number(block_number))
        .await
        .with_context(|| format!("fetching anchor block {block_number}"))?
        .ok_or_else(|| anyhow!("anchor block {block_number} not found"))?
        .header;
    let gas_limit = match profile.tx_gas_limit_override() {
        // A pinned profile limit (Unbounded) deliberately lifts the chain's caps.
        Some(gas) => gas,
        None => {
            let (_, hardforks) = chain_id_to_genesis_and_spec(chain_id).with_context(|| {
                format!("no fork schedule for chain {chain_id} to bound a transaction's gas by")
            })?;
            let spec = alloy_evm::spec_by_timestamp_and_block_number(
                &hardforks,
                anchor.timestamp,
                anchor.number,
            );
            // The most one transaction may use at the anchor block: its gas limit, and EIP-7825's
            // cap where active.
            let cap = gas_analyzer_estimator::effective_tx_gas_limit(anchor.gas_limit, spec);
            match tx_request.gas {
                // The chain could never run it, and the node would clamp or refuse it: refuse it
                // rather than commit a limit the trace didn't run under.
                Some(gas) if gas > cap => bail!(
                    "request gas {gas} exceeds the {cap} one transaction may use at block \
                     {block_number}; a signed transition commits the gas its trace ran under"
                ),
                Some(gas) => gas,
                None => cap,
            }
        }
    };
    tx_request.gas = Some(gas_limit);
    Ok(TracedInputs {
        caller,
        calldata,
        selector,
        value: tx_request.value.unwrap_or_default(),
        chain_id,
        anchor_block_number: block_number,
        anchor_block_hash: anchor.hash,
        gas_limit,
        block_gas_limit: profile.block_gas_limit_override().unwrap_or_default(),
        authorizations,
    })
}

/// What an encode run extracted for one call.
///
/// Only this crate constructs one, so the field set may grow.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct EncodedStateUpdates {
    /// The ABI-encoded state-update program: the payload that gets signed and applied on-chain.
    pub storage_updates: Bytes,
    /// How many operations the program carries; zero means the call changes nothing.
    pub update_count: usize,
    /// Gas to apply the program on-chain, priced under the real chain environment.
    pub gas_estimate: u64,
    /// Whether the gas figure came from the heuristic rather than execution.
    pub is_heuristic: bool,
    /// Opcodes the extractor could not represent and skipped.
    pub skipped_opcodes: HashSet<Opcode>,
    /// Which extractor produced the program.
    pub extraction: Extraction,
    /// Whether the revm executor came from the cache rather than being built for this run.
    pub executor_cache_hit: bool,
    /// What each phase of this run cost.
    pub timings: EncodePhaseTimings,
    /// The call's traced inputs, which the signed digest commits to.
    pub inputs: TracedInputs,
}

impl EncodedStateUpdates {
    /// The call's [`TracedInputs::inputs_hash`], for `verifyAndUpdate`.
    pub fn inputs_hash(&self) -> B256 {
        self.inputs.inputs_hash()
    }
}

/// Compute encoded state updates and gas estimate for a transaction call using EvmSketch.
///
/// Legacy-encoding convenience wrapper over
/// [`call_to_encoded_state_updates_with_evmsketch_mode`].
pub async fn call_to_encoded_state_updates_with_evmsketch(
    cache: &EvmSketchExecutorCache,
    rpc_url: impl AsRef<str>,
    tx_request: TransactionRequest,
    block_number: u64,
) -> Result<EncodedStateUpdates> {
    call_to_encoded_state_updates_with_evmsketch_mode(
        cache,
        rpc_url,
        tx_request,
        block_number,
        StateEncoding::Legacy,
    )
    .await
}

/// Compute encoded state updates and gas estimate for a transaction call using EvmSketch.
///
/// Simulates the call via `debug_traceCall` at the given block under the real chain environment,
/// extracts state updates under the chosen [`StateEncoding`], encodes them to ABI, and estimates gas.
/// Convenience wrapper over [`call_to_encoded_state_updates_with_evmsketch_profiled`] for the
/// [`SimProfile::Chain`] case.
pub async fn call_to_encoded_state_updates_with_evmsketch_mode(
    cache: &EvmSketchExecutorCache,
    rpc_url: impl AsRef<str>,
    tx_request: TransactionRequest,
    block_number: u64,
    encoding: StateEncoding,
) -> Result<EncodedStateUpdates> {
    call_to_encoded_state_updates_with_evmsketch_profiled(
        cache,
        rpc_url,
        tx_request,
        block_number,
        encoding,
        SimProfile::Chain,
    )
    .await
}

/// Compute encoded state updates and gas estimate for a transaction call using EvmSketch, under an
/// explicit [`StateEncoding`] and [`SimProfile`].
///
/// The encoding selects the *signed representation* of the payload; the profile selects the *EVM
/// environment the tracked function is simulated under*. They are independent axes.
///
/// The executor build step (~50–70 ms, 1× `eth_getBlockByNumber`; plus `eth_chainId` on the first
/// miss per URL) is skipped on cache hits. The HTTP connection pool for `rpc_url` is managed by
/// `cache` and shared across calls — pass a persistent `EvmSketchExecutorCache` for best performance;
/// for one-shot use pass `&EvmSketchExecutorCache::new(1)`.
///
/// Under [`SimProfile::Unbounded`] the call is simulated with the pinned unbounded gas limits
/// (`gas_analyzer_core::sim_profile`) so arbitrarily heavy compute can execute off-chain, and the
/// extracted updates must pass [`validate_unbounded_cost`]: applying the payload on-chain must cost
/// no more than the profile's budget, and it must contain no `CREATE`. A violation is a hard error —
/// signing a payload that cannot be mined produces a task nobody can settle.
///
/// Two things intentionally stay on the real chain's environment:
/// - the **gas estimate** for applying the payload (`verifyAndUpdate` lands in a real block, so it
///   must be priced under real limits);
/// - any `Call` ops inside the payload (they re-execute on-chain at real gas).
///
/// The node serving `debug_traceCall` must have its execution cap lifted
/// (`anvil --disable-block-gas-limit`, `geth --rpc.gascap=0`); otherwise heavy calls OOG inside the
/// tracer and extraction fails.
///
/// The returned [`TracedInputs`] are what the signed digest commits to, and the trace is pinned
/// to them:
/// - `block_number` is resolved to its hash once, and everything is traced and read at that hash,
///   so a reorg can't leave the commitment naming a block the trace never ran on.
/// - The request must name its sender (`from`): it is the caller the commitment binds.
/// - Its gas is resolved and set on the request: the profile's pinned limit, else the request's
///   own `gas`, else the most one transaction may use at the anchor block (its gas limit, capped
///   by EIP-7825 where active). Under the chain's own limits, request gas above that is refused,
///   as is a chain with no known fork schedule to bound it by.
/// - The trace node must not clamp the committed limit: its gas cap (`--rpc.gascap` on geth and
///   reth) must be at least [`TracedInputs::gas_limit`], or lifted. A node that clamps silently
///   traces under less gas than is committed.
#[tracing::instrument(name = "evmsketch.encode", skip_all, fields(block_number, encoding = ?encoding, profile = ?profile, extraction = tracing::field::Empty, state_update_count = tracing::field::Empty))]
pub async fn call_to_encoded_state_updates_with_evmsketch_profiled(
    cache: &EvmSketchExecutorCache,
    rpc_url: impl AsRef<str>,
    tx_request: TransactionRequest,
    block_number: u64,
    encoding: StateEncoding,
    profile: SimProfile,
) -> Result<EncodedStateUpdates> {
    let mut tx_request = tx_request;
    let rpc_url = rpc_url.as_ref();
    let provider = cache.get_or_create_trace_provider(rpc_url)?;

    let contract_address = tx_request
        .to
        .and_then(|t| match t {
            TxKind::Call(addr) => Some(addr),
            TxKind::Create => None,
        })
        .ok_or_else(|| anyhow!("Transaction must have a 'to' address"))?;

    let inputs = resolve_traced_inputs(
        cache,
        rpc_url,
        &provider,
        &mut tx_request,
        block_number,
        profile,
    )
    .await?;
    let failed_inputs = inputs.clone();
    async move {
    let caller_address = inputs.caller;
    // The call's `msg.value`, kept for the gas estimate below: a payload whose updates spend or
    // check that ETH reverts if it is replayed without it.
    let tx_value = inputs.value;
    let sets_code = sets_code(&tx_request);
    let authorities = authorities(&tx_request);

    // Collect storage hints from the EIP-2930 access list before tx_request
    // is consumed by get_trace_from_call. Address-only entries (no storage keys)
    // are included with an empty slot list so their account info is prefetched.
    let mut storage_hints: HashMap<Address, Vec<B256>> = HashMap::new();
    if let Some(al) = &tx_request.access_list {
        for item in al.iter() {
            storage_hints
                .entry(item.address)
                .or_default()
                .extend(item.storage_keys.iter().copied());
        }
    }

    let block_id = BlockId::from(inputs.anchor_block_hash);

    // Extract the state updates (hybrid prestate/struct-log path) and build the executor
    // concurrently — they are independent, so on a cache miss this hides the executor build behind
    // the trace fetch.
    let mux = cache.mux_support(rpc_url);
    let (extracted, (executor, executor_lookup)) = tokio::try_join!(
        extract_state_updates_hybrid(
            &provider,
            &mux,
            tx_request,
            block_id,
            contract_address,
            encoding,
            profile,
        ),
        cache.get_or_build_at_hash_timed(rpc_url, block_number, inputs.anchor_block_hash),
    )?;
    let Extracted {
        mut state_updates,
        skipped_opcodes,
        mut call_gas_total,
        extraction,
        trace_fetch,
        parse,
    } = extracted;
    // EIP-7702 authorizations change code before the call runs, so the block's code isn't what
    // ran: check stateless reads by running them, and leave the authorities' code reads unpinned.
    if sets_code {
        unpin_stateless_reads(&mut state_updates)?;
        drop_code_reads_of(&mut state_updates, &authorities);
    }
    // A read pinned by its code is never run at settlement: its gas leaves the call gas.
    let pinned_gas = resolve_code_hashes(&provider, block_id, &mut state_updates).await?;
    call_gas_total = call_gas_total.saturating_sub(pinned_gas);
    tracing::Span::current().record("state_update_count", state_updates.len());

    // The unbounded profile's whole bargain: compute may be unbounded, the payload that lands
    // on-chain may not. Enforced before signing/estimating anything.
    //
    // Priced against the more expensive signature scheme's verification floor, because the payload
    // is signed before the scheme is fixed — accepting under the cheaper one could admit a payload
    // the other cannot carry. The bound is analytic (a pure function of the payload) rather than the
    // revm estimate computed below: this verdict is part of what operators must agree on, and
    // anything derived from live-fetched state could put two honest operators on opposite sides of
    // the boundary.
    if let Some(budget) = profile.payload_gas_budget() {
        let signature_floor = SignatureType::Bls.turetzky_upper_gas_limit();
        let cost = validate_unbounded_cost(&state_updates, call_gas_total, signature_floor, budget)
            .map_err(|violation| {
                anyhow!(
                    "unbounded-profile payload rejected for consumer {contract_address}: {violation}"
                )
            })?;
        tracing::debug!(
            stores = cost.stores,
            calls = cost.calls,
            logs = cost.logs,
            applied_gas_upper_bound = cost.applied_gas_upper_bound,
            budget,
            "unbounded payload fits the on-chain transaction budget"
        );
    }

    let storage_updates = encode_state_updates_to_abi(&state_updates);

    // Merge access-list hints with slots derived from state_updates.
    // Store slots all land at contract_address (one eth_getProof call for all of them).
    // Call targets get account-info-only prefetch (empty key list).
    let mut all_hints = hints_from_state_updates(contract_address, &state_updates);
    for (addr, slots) in storage_hints {
        all_hints.entry(addr).or_default().extend(slots);
    }

    let (gas_estimate, estimate) = executor
        .estimate_state_changes_gas_with_hints_timed(
            contract_address,
            caller_address,
            &state_updates,
            &all_hints,
            tx_value,
        )
        .await?;

    Ok::<_, anyhow::Error>(EncodedStateUpdates {
        storage_updates,
        update_count: state_updates.len(),
        gas_estimate,
        is_heuristic: false,
        skipped_opcodes,
        extraction,
        executor_cache_hit: executor_lookup.cache_hit,
        timings: EncodePhaseTimings {
            trace_fetch,
            parse,
            executor_build: executor_lookup.build,
            prefetch: estimate.prefetch,
            revm_estimate: estimate.execute,
        },
        inputs,
    })
    }
    .await
    .map_err(|error| with_failed_inputs(error, &failed_inputs))
}

/// Extract `(state_updates, skipped_opcodes)` for a simulated call under `encoding`.
///
/// [`StateEncoding::PrestateNet`] reads the cheap tracers and emits the net form for calls that admit
/// it, encoding the rest with its struct-log extractor; the other encodings always take the struct-log
/// path. The struct-log path owns `tx_request`, so the prestate path only borrows it.
///
/// A tracer failure under `PrestateNet` is an **error**, never a quiet downgrade to the struct-log
/// representation. The encoded updates are hashed into the signed task digest, so an operator whose
/// node lacks `prestateTracer`/`callTracer` silently switching representations would sign a digest no
/// other operator can match — turning a node-configuration difference into a consensus split. Failing
/// the task is recoverable; signing a divergent digest is not.
///
/// `skipped_opcodes` is always empty on the net form: neither tracer reports opcodes, so `TSTORE`
/// (which the canonical extractor flags) is invisible there. That only affects reporting — transient
/// storage is discarded at the end of the transaction and eligibility already rules out the external
/// calls that could observe it, so it cannot change the extracted diff.
#[allow(clippy::too_many_arguments)]
async fn extract_state_updates_hybrid<P: Provider + DebugApi>(
    provider: &P,
    mux: &MuxSupport,
    tx_request: TransactionRequest,
    block: BlockId,
    consumer: Address,
    encoding: StateEncoding,
    profile: SimProfile,
) -> Result<Extracted> {
    // Time the prestate attempt whether or not it succeeds: on a fallback its tracers were still
    // paid for, and hiding that would make the net form look free when it is not.
    let mut trace_fetch = Duration::ZERO;
    let mut attempted_prestate = false;
    if encoding.signs_prestate_net() {
        attempted_prestate = true;
        let started = Instant::now();
        let net = try_prestate_net(provider, mux, &tx_request, block, consumer, profile).await?;
        trace_fetch += started.elapsed();
        if let Some(updates) = net {
            tracing::Span::current().record("extraction", Extraction::PrestateNet.as_str());
            // The net form carries no `Call` ops by construction (eligibility rejects them), so
            // no external call gas rides with it.
            return Ok(Extracted {
                state_updates: updates,
                skipped_opcodes: HashSet::new(),
                call_gas_total: 0,
                extraction: Extraction::PrestateNet,
                trace_fetch,
                parse: Duration::ZERO,
            });
        }
    }
    let extraction = if attempted_prestate {
        Extraction::PrestateFallback
    } else {
        Extraction::StructLog
    };
    tracing::Span::current().record("extraction", extraction.as_str());

    let started = Instant::now();
    let trace = get_trace_from_call_with_profile(provider, tx_request, block, profile).await?;
    trace_fetch += started.elapsed();

    let started = Instant::now();
    let (state_updates, skipped_opcodes, call_gas_total) = match encoding.struct_log_encoder() {
        // Re-entry detection is off (`None`): the simulation path never surfaces
        // the flag — only the historical-tx analyzers do.
        StructLogEncoder::Legacy => {
            // The consumer as origin, which `SELFBALANCE`'s pin reads; it also turns on re-entry
            // detection, whose flag this path doesn't surface.
            let extract = compute_state_updates(trace, Some(consumer))?;
            (
                extract.state_updates,
                extract.skipped_opcodes,
                extract.call_gas_total,
            )
        }
        StructLogEncoder::Canonical => compute_state_updates_canonical(trace, consumer)?,
    };
    Ok(Extracted {
        state_updates,
        skipped_opcodes,
        call_gas_total,
        extraction,
        trace_fetch,
        parse: started.elapsed(),
    })
}

/// One extraction run's output and what its phases cost.
struct Extracted {
    state_updates: Vec<StateUpdate>,
    skipped_opcodes: HashSet<Opcode>,
    call_gas_total: u64,
    extraction: Extraction,
    trace_fetch: Duration,
    parse: Duration,
}

/// The observation scan run in-process (see [`local_scan`]): `Some` with its answer when a revm
/// replay of the call reproduced the node's run, `None` when the node has to be asked instead.
///
/// The node's own scan is a JavaScript tracer that runs on every step, which on a heavy call takes
/// longer than a signing round. The replay needs only the call's touched state, which the node's
/// native `prestateTracer` reports in one cheap request, and the environment the node gives the
/// call, which a probe run through the same request path reads.
///
/// A replay that diverges costs those requests on top of the node's scan. They are bounded by the
/// touched state, not the call's steps, so the fallback isn't started alongside the replay: that
/// would put the per-step tracer on the node for every call, which is the load this avoids.
async fn local_observation<P: Provider + DebugApi>(
    provider: &P,
    support: &MuxSupport,
    diff: &DiffMode,
    frame: &CallFrame,
    tx_request: &TransactionRequest,
    block: BlockId,
    profile: SimProfile,
) -> Option<Option<String>> {
    // A tag such as `latest` can move between requests, pairing the traces with another block's
    // header, so only a fixed block is replayed. The signed path always names one.
    if !matches!(
        block,
        BlockId::Hash(_) | BlockId::Number(BlockNumberOrTag::Number(_))
    ) {
        tracing::debug!(%block, "can't replay a call at a block tag; asking the node to scan it");
        return None;
    }
    if let Some(reason) = local_scan::unreplayable_request(tx_request) {
        tracing::debug!(%reason, "can't replay the call locally; asking the node to scan it");
        return None;
    }
    if support.replay_is_paused() {
        tracing::debug!(
            "the endpoint keeps failing the environment probe; asking the node to scan"
        );
        return None;
    }
    // The probe fails fast where the endpoint can't serve it, and the prestate is the larger
    // request, so a failed probe drops the prestate request rather than waiting for it.
    let fetched = tokio::try_join!(
        async {
            get_prestate_from_call_with_profile(provider, tx_request.clone(), block, profile)
                .await
                .map_err(ReplayFetch::Prestate)
        },
        async {
            // The values the node gives the call, which can differ from the block's header.
            let node_env = gas_analyzer_rpc::get_simulated_env_with_profile(
                provider, tx_request, block, profile,
            )
            .await
            .map_err(ReplayFetch::Probe)?;
            match local_scan::unreplayable_env(&node_env) {
                Some(reason) => Err(ReplayFetch::Probe(anyhow!(reason))),
                None => Ok(node_env),
            }
        },
    );
    let (pre, node_env) = match fetched {
        Ok(fetched) => {
            support.probe_answered();
            fetched
        }
        Err(ReplayFetch::Probe(e)) => {
            let paused = support.probe_failed();
            tracing::info!(error = %e, paused, "the endpoint can't serve the local replay; asking the node to scan it");
            return None;
        }
        Err(ReplayFetch::Prestate(e)) => {
            tracing::debug!(error = %e, "can't replay the call locally; asking the node to scan it");
            return None;
        }
    };
    // The fork the node ran the call under, from the block it ran it in. A chain the analyzer has
    // no fork schedule for runs under revm's default; a fork that changed what the call did would
    // show up as a divergence.
    let spec = chain_id_to_genesis_and_spec(node_env.chain_id)
        .map(|(_, hardforks)| {
            alloy_evm::spec_by_timestamp_and_block_number(
                &hardforks,
                node_env.timestamp,
                node_env.number,
            )
        })
        .unwrap_or_default();
    let env = local_scan::ScanEnv {
        spec,
        node: node_env,
    };
    let (diff, frame, tx) = (diff.clone(), frame.clone(), tx_request.clone());
    let scanned = tokio::task::spawn_blocking(move || {
        local_scan::scan_observations(&pre, &frame, &diff, &tx, &env)
    })
    .await;
    match scanned {
        Ok(Ok(local_scan::LocalScan::Observed(observed))) => Some(observed),
        Ok(Ok(local_scan::LocalScan::Diverged(reason))) => {
            tracing::info!(%reason, "the local replay diverged from the node's run; asking the node to scan it");
            None
        }
        Ok(Err(e)) => {
            tracing::info!(error = %e, "the local replay failed; asking the node to scan it");
            None
        }
        Err(e) => {
            tracing::info!(error = %e, "the local replay panicked; asking the node to scan it");
            None
        }
    }
}

/// Which of the local replay's requests failed: a probe failure says the endpoint can't serve the
/// replay, a prestate failure may be about the call.
enum ReplayFetch {
    Probe(anyhow::Error),
    Prestate(anyhow::Error),
}

/// Build the prestate net form: `Ok(Some(updates))` when the call admits it, `Ok(None)` when the net
/// form cannot represent the call and the struct-log extractor must produce the program, `Err` when
/// the tracers are unavailable or fail, or an [`EvmFailure`] when the call itself failed. Never
/// returns an unsound diff.
async fn try_prestate_net<P: Provider + DebugApi>(
    provider: &P,
    mux: &MuxSupport,
    tx_request: &TransactionRequest,
    block: BlockId,
    consumer: Address,
    profile: SimProfile,
) -> Result<Option<Vec<StateUpdate>>> {
    let (diff, frame) =
        prestate_diff_and_call_frame(provider, mux, tx_request, block, profile).await?;
    // The root frame already proves the call failed. The struct-log trace the fallback would fetch
    // is the heaviest response of the three, so it would only rerun the call to say the same, and a
    // timeout there would surface as an untyped, retryable error.
    if let Some(reason) = frame_failure(&frame) {
        return Err(anyhow::Error::new(EvmFailure::new(reason)));
    }
    match classify_prestate_eligibility(&frame, &diff, consumer) {
        PrestateEligibility::Eligible => {
            // The net form can't carry the checks a program pins its reads with, so a call that
            // read anything outside the consumer goes to the struct-log encoder.
            let observed = match static_observation(&frame) {
                Some(reason) => Some(reason),
                None => {
                    match local_observation(
                        provider, mux, &diff, &frame, tx_request, block, profile,
                    )
                    .await
                    {
                        Some(observed) => observed,
                        // A scan that fails says nothing either way: the struct-log encoder pins
                        // what the call read, so it takes the call instead of failing the encode.
                        None => match get_observation_from_call_with_profile(
                            provider,
                            tx_request.clone(),
                            block,
                            profile,
                        )
                        .await
                        {
                            Ok(observed) => observed,
                            Err(e) => Some(format!("the observation scan failed: {e:#}")),
                        },
                    }
                }
            };
            if let Some(reason) = observed {
                tracing::debug!(reason = %reason, "call observes outside the consumer; using struct-log encoder");
                return Ok(None);
            }
            Ok(Some(build_state_updates_from_prestate(
                consumer, &diff, &frame,
            )))
        }
        PrestateEligibility::Fallback(reason) => {
            tracing::debug!(reason = %reason, "call has no net form; using struct-log encoder");
            Ok(None)
        }
    }
}

/// How long an endpoint that will not serve `muxTracer` goes without being asked. Long enough that
/// the wasted request is negligible, short enough that a plan change, an upgrade or a backend swap
/// behind the URL is picked up without a restart.
const MUX_PAUSE: Duration = Duration::from_secs(60 * 60);

/// Rejections in a row, with no answer in between, after which `muxTracer` is paused. A few, so a
/// burst of call-specific failures such as tracer timeouts on heavy calls does not pause it.
const MUX_REJECTIONS_BEFORE_PAUSE: u32 = 3;

/// How long an endpoint that keeps failing the environment probe goes without a local replay.
/// Shorter than the mux pause: while it lasts, heavy calls fall back to the node's per-step scan.
const REPLAY_PAUSE: Duration = Duration::from_secs(10 * 60);

/// Failed environment probes in a row, with no answer in between, after which the local replay is
/// paused. A few, so a transient RPC error doesn't pause it.
const REPLAY_PROBE_FAILURES_BEFORE_PAUSE: u32 = 3;

/// What a trace endpoint has shown about `muxTracer`, shared by every request to it.
///
/// An endpoint that says it lacks `muxTracer`, answers it in an unusable shape, or keeps rejecting
/// it is paused: requests go straight to the separate tracers until the pause ends. Pausing only
/// ever costs speed, never correctness, since both paths return the same frames.
///
/// It also records whether the endpoint answers the local replay's environment probe. One that
/// keeps failing it has the replay paused the same way, so heavy calls stop paying the replay's
/// requests before the node's own scan, which gives the same answer.
#[derive(Debug)]
pub(crate) struct MuxSupport {
    pause: Duration,
    epoch: Instant,
    /// Milliseconds after `epoch` until which `muxTracer` is not requested.
    paused_until_ms: AtomicU64,
    rejections: AtomicU32,
    /// Milliseconds after `epoch` until which the local replay isn't tried, because the endpoint
    /// kept failing its environment probe (no state overrides on `debug_traceCall`, or a chain
    /// whose EVM lacks the probe's opcodes).
    replay_paused_until_ms: AtomicU64,
    probe_failures: AtomicU32,
}

impl Default for MuxSupport {
    fn default() -> Self {
        Self::with_pause(MUX_PAUSE)
    }
}

impl MuxSupport {
    fn with_pause(pause: Duration) -> Self {
        Self {
            pause,
            epoch: Instant::now(),
            paused_until_ms: AtomicU64::new(0),
            rejections: AtomicU32::new(0),
            replay_paused_until_ms: AtomicU64::new(0),
            probe_failures: AtomicU32::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn is_paused(&self) -> bool {
        self.now_ms() < self.paused_until_ms.load(Ordering::Relaxed)
    }

    fn pause(&self) {
        let until = self
            .now_ms()
            .saturating_add(u64::try_from(self.pause.as_millis()).unwrap_or(u64::MAX));
        self.paused_until_ms.store(until, Ordering::Relaxed);
        self.rejections.store(0, Ordering::Relaxed);
    }

    /// The endpoint served the request, whatever became of the call.
    fn answered(&self) {
        self.rejections.store(0, Ordering::Relaxed);
    }

    fn replay_is_paused(&self) -> bool {
        self.now_ms() < self.replay_paused_until_ms.load(Ordering::Relaxed)
    }

    /// The endpoint answered the environment probe.
    fn probe_answered(&self) {
        self.probe_failures.store(0, Ordering::Relaxed);
    }

    /// Records a failed environment probe, pausing the local replay when it is one too many.
    /// Returns whether it did. Pausing costs only speed: the node's own scan gives the same answer.
    fn probe_failed(&self) -> bool {
        let pause = self.probe_failures.fetch_add(1, Ordering::Relaxed) + 1
            >= REPLAY_PROBE_FAILURES_BEFORE_PAUSE;
        if pause {
            let until = self
                .now_ms()
                .saturating_add(u64::try_from(REPLAY_PAUSE.as_millis()).unwrap_or(u64::MAX));
            self.replay_paused_until_ms.store(until, Ordering::Relaxed);
            self.probe_failures.store(0, Ordering::Relaxed);
        }
        pause
    }

    /// Records a rejection, pausing `muxTracer` when it is one too many. Returns whether it did.
    fn rejected(&self) -> bool {
        let pause =
            self.rejections.fetch_add(1, Ordering::Relaxed) + 1 >= MUX_REJECTIONS_BEFORE_PAUSE;
        if pause {
            self.pause();
        }
        pause
    }
}

/// The prestate diff and `callTracer` frame the net form is built from.
///
/// Each tracer request re-simulates the call, and for the heavy-compute calls this encoding exists
/// to serve that simulation dominates the request, so one `muxTracer` request runs it once for
/// both. Otherwise the two tracers go concurrently, which costs a second execution but no extra
/// latency, and returns the same frames.
///
/// Only an error the EVM raised is returned without trying the separate tracers: it would recur
/// on both, so retrying would only execute the failing call twice more. Anything else may be
/// about the mux rather than the call (a tracer timeout the mux's extra hooks tipped over, a
/// load-balanced backend that refuses it), so it falls back, at the cost of the separate requests
/// on a call that may fail again.
async fn prestate_diff_and_call_frame<P: Provider + DebugApi>(
    provider: &P,
    mux: &MuxSupport,
    tx_request: &TransactionRequest,
    block: BlockId,
    profile: SimProfile,
) -> Result<(DiffMode, CallFrame)> {
    if !mux.is_paused() {
        match get_prestate_diff_and_call_frame_with_profile(
            provider,
            tx_request.clone(),
            block,
            profile,
        )
        .await?
        {
            MuxedTraces::Frames(frames) => {
                mux.answered();
                return Ok(*frames);
            }
            MuxedTraces::Rejected {
                reason,
                payload: Some(payload),
            } if is_evm_failure(&payload) => {
                mux.answered();
                return Err(anyhow::Error::new(EvmFailure::new(format!(
                    "muxTracer debug_trace_call failed: {reason}"
                ))));
            }
            MuxedTraces::Rejected { reason, .. } => {
                if mux.rejected() {
                    tracing::warn!(%reason, pause_secs = mux.pause.as_secs(), "muxTracer rejected repeatedly; pausing it for this endpoint");
                } else {
                    tracing::warn!(%reason, "muxTracer request rejected; requesting the tracers separately");
                }
            }
            MuxedTraces::Unsupported => {
                mux.pause();
                tracing::info!(
                    pause_secs = mux.pause.as_secs(),
                    "endpoint lacks muxTracer; pausing it for this endpoint"
                );
            }
            MuxedTraces::Malformed(reason) => {
                mux.pause();
                tracing::warn!(%reason, pause_secs = mux.pause.as_secs(), "muxTracer answered in an unusable shape; pausing it for this endpoint");
            }
        }
    }
    tokio::try_join!(
        get_prestate_diff_from_call_with_profile(provider, tx_request.clone(), block, profile),
        get_call_frame_from_call_with_profile(provider, tx_request.clone(), block, profile),
    )
}

// ============================================================================
// Nested settlement
// ============================================================================

/// `type(IGasKillerNested).interfaceId` in solidity-sdk v0.3.0. `TreeSubmission.inputsHash` moved
/// it from v0.2.0's `0x78481874`, so a v0.2.0 consumer, whose `rootLeaf` this crate no longer
/// produces, is never nested.
pub const GAS_KILLER_NESTED_INTERFACE_ID: [u8; 4] = [0xcc, 0xa9, 0xd5, 0x00];
/// `supportsInterface(bytes4)`
const SUPPORTS_INTERFACE_SELECTOR: [u8; 4] = [0x01, 0xff, 0xc9, 0xa7];
/// `schnorrRegistry()`
const SCHNORR_REGISTRY_SELECTOR: [u8; 4] = [0x5c, 0xc3, 0x74, 0x50];

/// A call split into per-frame programs for nested settlement.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct EncodedFrameTree {
    /// Frames in execution order, root first. A single frame means nothing was nested and the
    /// call settles through `verifyAndUpdate` exactly as without nesting.
    pub frames: Vec<FrameProgram>,
    /// Every contract whose transition counter the call moves.
    pub counter_moves: std::collections::BTreeSet<Address>,
    /// The tree priced in execution order and totalled by [`frame_tree_total`]. An estimate for
    /// reporting savings; which frames nest is decided by the cost model.
    pub gas_estimate: u64,
    pub skipped_opcodes: HashSet<Opcode>,
    pub extraction: Extraction,
    pub executor_cache_hit: bool,
    pub timings: EncodePhaseTimings,
    /// The root call's traced inputs, which the root leaf commits to.
    pub inputs: TracedInputs,
}

impl EncodedFrameTree {
    /// The root call's [`TracedInputs::inputs_hash`].
    pub fn inputs_hash(&self) -> B256 {
        self.inputs.inputs_hash()
    }

    /// Hash and package the tree for `verifyAndUpdateTree`, binding the traced call's chain,
    /// selector, `msg.value` and [`Self::inputs_hash`] into the leaves, so none can disagree with
    /// the trace.
    pub fn encode(&self, expiry_block: u64) -> Result<gas_analyzer_core::nested::EncodedTree> {
        gas_analyzer_core::nested::encode_frame_tree(
            &self.frames,
            self.inputs.selector,
            self.inputs_hash(),
            self.inputs.value,
            self.inputs.chain_id,
            expiry_block,
        )
    }
}

/// Like [`call_to_encoded_state_updates_with_evmsketch_profiled`], but a `CALL` into another
/// SDK consumer that shares the root's registry becomes its own frame.
///
/// The root call's inputs are resolved, and the trace pinned to them, exactly as there: at the
/// anchor block's hash, from a required `from`, under a resolved gas limit the trace node must
/// not clamp.
///
/// Whether a callee can be nested is read at the anchor block, the state the call is traced
/// against, so every operator answers the same way. A read that reverts means the callee is not
/// a nestable consumer; any other RPC failure fails the run rather than guessing, since a guess
/// could split operators across two different trees.
///
/// Only the canonical encoder splits a trace: the legacy encoder drops callee writes, and the
/// prestate net form never applies to a call that makes a regular `CALL`. Under
/// [`StateEncoding::PrestateNet`] a call the net form represents is returned as a single frame.
#[tracing::instrument(name = "evmsketch.encode_frame_tree", skip_all, fields(block_number, encoding = ?encoding, profile = ?profile, frame_count = tracing::field::Empty))]
#[allow(clippy::too_many_arguments)]
pub async fn call_to_frame_tree_with_evmsketch(
    cache: &EvmSketchExecutorCache,
    rpc_url: impl AsRef<str>,
    tx_request: TransactionRequest,
    block_number: u64,
    encoding: StateEncoding,
    profile: SimProfile,
    cost: &NestingCostModel,
) -> Result<EncodedFrameTree> {
    let mut tx_request = tx_request;
    if encoding == StateEncoding::Legacy {
        bail!(
            "nested settlement needs the canonical encoder; the legacy encoding cannot split a trace"
        );
    }
    let rpc_url = rpc_url.as_ref();
    let provider = cache.get_or_create_trace_provider(rpc_url)?;
    let root = tx_request
        .to
        .and_then(|t| match t {
            TxKind::Call(addr) => Some(addr),
            TxKind::Create => None,
        })
        .ok_or_else(|| anyhow!("Transaction must have a 'to' address"))?;
    let inputs = resolve_traced_inputs(
        cache,
        rpc_url,
        &provider,
        &mut tx_request,
        block_number,
        profile,
    )
    .await?;
    let failed_inputs = inputs.clone();
    async move {
        let caller_address = inputs.caller;
        let tx_value = inputs.value;
        let anchor_block_hash = inputs.anchor_block_hash;
        let block = BlockId::from(anchor_block_hash);
        let sets_code = sets_code(&tx_request);
        let authorities = authorities(&tx_request);

        let mut trace_fetch = Duration::ZERO;
        let mut extraction = Extraction::StructLog;
        if encoding.signs_prestate_net() {
            let started = Instant::now();
            let mux = cache.mux_support(rpc_url);
            let net = try_prestate_net(&provider, &mux, &tx_request, block, root, profile).await?;
            trace_fetch += started.elapsed();
            extraction = Extraction::PrestateFallback;
            if let Some(updates) = net {
                let (executor, lookup) = cache
                    .get_or_build_at_hash_timed(rpc_url, block_number, anchor_block_hash)
                    .await?;
                let hints = hints_from_state_updates(root, &updates);
                let (gas_estimate, estimate) = executor
                    .estimate_state_changes_gas_with_hints_timed(
                        root,
                        caller_address,
                        &updates,
                        &hints,
                        tx_value,
                    )
                    .await?;
                let frame = FrameProgram {
                    target: root,
                    caller: Address::ZERO,
                    value: U256::ZERO,
                    calldata_hash: B256::ZERO,
                    transition_index: tracker_index(&updates),
                    updates,
                    children: Vec::new(),
                };
                return Ok(EncodedFrameTree {
                    counter_moves: std::iter::once(root).collect(),
                    frames: vec![frame],
                    gas_estimate,
                    skipped_opcodes: HashSet::new(),
                    extraction: Extraction::PrestateNet,
                    executor_cache_hit: lookup.cache_hit,
                    timings: EncodePhaseTimings {
                        trace_fetch,
                        parse: Duration::ZERO,
                        executor_build: lookup.build,
                        prefetch: estimate.prefetch,
                        revm_estimate: estimate.execute,
                    },
                    inputs: inputs.clone(),
                });
            }
        }

        let started = Instant::now();
        let ((trace, nestable), (executor, executor_lookup)) = tokio::try_join!(
            async {
                let trace =
                    get_trace_from_call_with_profile(&provider, tx_request, block, profile).await?;
                let nestable = nestable_callees(&provider, &trace, root, block).await?;
                Ok::<_, anyhow::Error>((trace, nestable))
            },
            cache.get_or_build_at_hash_timed(rpc_url, block_number, anchor_block_hash),
        )?;
        trace_fetch += started.elapsed();

        let started = Instant::now();
        // As for a flat program: authorizations change code before the call runs, so its reads are
        // checked by running them, and the split prices nesting that way.
        let split = if sets_code {
            compute_frame_tree_canonical_running_reads
        } else {
            compute_frame_tree_canonical
        };
        let mut tree = split(trace, root, &|a| nestable.contains(&a), cost)?;
        let parse = started.elapsed();
        tracing::Span::current().record("frame_count", tree.frames.len());
        for frame in &mut tree.frames {
            // Code the authorizations set isn't the block's: those reads stay unpinned.
            drop_code_reads_of(&mut frame.updates, &authorities);
            // A read pinned by its code is never run at settlement: its gas leaves the call gas.
            let pinned_gas = resolve_code_hashes(&provider, block, &mut frame.updates).await?;
            tree.call_gas_total = tree.call_gas_total.saturating_sub(pinned_gas);
        }

        // The whole tree lands in one transaction, so the unbounded profile's payload budget covers
        // every frame together.
        if let Some(budget) = profile.payload_gas_budget() {
            let all: Vec<StateUpdate> = tree
                .frames
                .iter()
                .flat_map(|f| without_nested_ops(&f.updates))
                .collect();
            let signature_floor = SignatureType::Bls.turetzky_upper_gas_limit();
            validate_unbounded_tree_cost(
                &all,
                tree.call_gas_total,
                tree.create_gas_total,
                signature_floor,
                budget,
            )
            .map_err(|violation| {
                anyhow!("unbounded-profile payload rejected for consumer {root}: {violation}")
            })?;
        }

        let mut hints: HashMap<Address, Vec<B256>> = HashMap::new();
        for frame in &tree.frames {
            for (address, slots) in
                hints_from_state_updates(frame.target, &without_nested_ops(&frame.updates))
            {
                hints.entry(address).or_default().extend(slots);
            }
        }
        let (frame_gas, estimate) = executor
            .estimate_frame_tree_gas_with_hints_timed(
                &tree.frames,
                caller_address,
                &hints,
                tx_value,
            )
            .await?;
        let gas_estimate = frame_tree_total(&frame_gas, cost);
        let (prefetch, revm_estimate) = (estimate.prefetch, estimate.execute);

        Ok::<_, anyhow::Error>(EncodedFrameTree {
            frames: tree.frames,
            counter_moves: tree.counter_moves,
            gas_estimate,
            skipped_opcodes: tree.skipped_opcodes,
            extraction,
            executor_cache_hit: executor_lookup.cache_hit,
            timings: EncodePhaseTimings {
                trace_fetch,
                parse,
                executor_build: executor_lookup.build,
                prefetch,
                revm_estimate,
            },
            inputs,
        })
    }
    .await
    .map_err(|error| with_failed_inputs(error, &failed_inputs))
}

/// The transition index a program's tracker store implies, for programs not built from a
/// struct-log trace.
fn tracker_index(updates: &[StateUpdate]) -> Option<U256> {
    updates.iter().find_map(|u| match u {
        StateUpdate::Store(s) if s.slot == STATE_TRACKER_SLOT => {
            Some(U256::from_be_bytes(s.value.0).saturating_sub(U256::from(1)))
        }
        _ => None,
    })
}

/// The `CALL` targets in `trace` that are nestable consumers: they report `IGasKillerNested`
/// and share the root's registry. Empty when the root itself cannot settle a tree.
async fn nestable_callees<P: Provider>(
    provider: &P,
    trace: &alloy::rpc::types::trace::geth::DefaultFrame,
    root: Address,
    block: BlockId,
) -> Result<HashSet<Address>> {
    let mut nestable = HashSet::new();
    let Some(registry) = nested_registry(provider, root, block).await? else {
        return Ok(nestable);
    };
    let callees: std::collections::BTreeSet<Address> = trace
        .struct_logs
        .iter()
        .filter(|l| l.op.as_ref() == "CALL" && l.error.is_none())
        .filter_map(|l| {
            let stack = l.stack.as_ref()?;
            stack
                .get(stack.len().wrapping_sub(2))
                .map(|v| Address::from_word((*v).into()))
        })
        .collect();
    let probes: Vec<(Address, Option<Address>)> = stream::iter(callees)
        .map(|callee| async move {
            Ok::<_, anyhow::Error>((callee, nested_registry(provider, callee, block).await?))
        })
        .buffer_unordered(NESTABILITY_PROBE_CONCURRENCY)
        .try_collect()
        .await?;
    nestable.extend(
        probes
            .into_iter()
            .filter(|(_, r)| *r == Some(registry))
            .map(|(callee, _)| callee),
    );
    Ok(nestable)
}

/// Callees probed at once: a trace can call hundreds of contracts, and rate-limited RPCs fail
/// a burst rather than queue it.
const NESTABILITY_PROBE_CONCURRENCY: usize = 8;

/// `Some(registry)` when `contract` reports `IGasKillerNested` at `block`, `None` when it does
/// not or the read fails in the EVM. Node and transport failures are errors.
async fn nested_registry<P: Provider>(
    provider: &P,
    contract: Address,
    block: BlockId,
) -> Result<Option<Address>> {
    let mut probe = SUPPORTS_INTERFACE_SELECTOR.to_vec();
    let mut word = [0u8; 32];
    word[..4].copy_from_slice(&GAS_KILLER_NESTED_INTERFACE_ID);
    probe.extend_from_slice(&word);
    let Some(supports) = static_read(provider, contract, probe, block).await? else {
        return Ok(None);
    };
    if supports.len() != 32 || U256::from_be_slice(&supports).is_zero() {
        return Ok(None);
    }
    let Some(registry) = static_read(
        provider,
        contract,
        SCHNORR_REGISTRY_SELECTOR.to_vec(),
        block,
    )
    .await?
    else {
        return Ok(None);
    };
    if registry.len() != 32 {
        return Ok(None);
    }
    Ok(Some(Address::from_slice(&registry[12..])))
}

/// Gas for each probe read. Left unset, `eth_call` runs with the node's configured gas cap, so a
/// read that runs out of gas would be "not nestable" on one operator's node and nestable on
/// another's. Far above what an ERC-165 read needs, far below any client's default cap.
const NESTABILITY_PROBE_GAS: u64 = 1_000_000;

/// `eth_call` at `block`: `Ok(None)` when the call fails in the EVM, `Err` when the node could
/// not answer.
async fn static_read<P: Provider>(
    provider: &P,
    to: Address,
    data: Vec<u8>,
    block: BlockId,
) -> Result<Option<Bytes>> {
    let request = TransactionRequest::default()
        .to(to)
        .input(data.into())
        .gas_limit(NESTABILITY_PROBE_GAS);
    match provider.call(request).block(block).await {
        Ok(out) => Ok(Some(out)),
        Err(alloy::transports::RpcError::ErrorResp(payload)) if is_evm_failure(&payload) => {
            Ok(None)
        }
        Err(e) => Err(anyhow!("eth_call to {to} failed: {e}")),
    }
}

/// Whether an `eth_call` error response reports the call failing in the EVM, which at a pinned
/// block is a property of the state, so every operator sees it.
///
/// Not every error response qualifies: a lagging node's "header not found", a pruned node's
/// "missing trie node", an RPC timeout or a rate limit say nothing about the callee, and
/// reading those as "not nestable" would let one operator's node change the signed tree.
/// Anything unrecognised therefore stays an error and fails the run.
fn is_evm_failure(payload: &alloy_json_rpc::ErrorPayload) -> bool {
    // 3: execution reverted (geth, Erigon, reth). -32015: Nethermind's VM execution error.
    const EVM_FAILURE_CODES: [i64; 2] = [3, -32015];
    // geth/Erigon name the halt.
    const EVM_FAILURE_MESSAGES: [&str; 6] = [
        "revert",
        "out of gas",
        "invalid opcode",
        "stack underflow",
        "stack overflow",
        "invalid jump destination",
    ];
    let message = payload.message.to_lowercase();
    // reth wraps database and other internal failures as "Revm error: <reason>", whatever the
    // reason's text says.
    if message.starts_with("revm error") {
        return false;
    }
    // reth reports a halt as "EVM error: <reason>", only ever at the start.
    EVM_FAILURE_CODES.contains(&payload.code)
        || message.starts_with("evm error")
        || EVM_FAILURE_MESSAGES.iter().any(|m| message.contains(m))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, bytes};
    use alloy::providers::ProviderBuilder;
    use gas_analyzer_core::types::IStateUpdateTypes;

    /// These strings become Prometheus label values downstream, so they are API: renaming one
    /// silently splits a metric series in two.
    #[test]
    fn test_extraction_label_names_are_stable() {
        assert_eq!(Extraction::PrestateNet.as_str(), "prestate_net");
        assert_eq!(Extraction::StructLog.as_str(), "struct_log");
        assert_eq!(Extraction::PrestateFallback.as_str(), "prestate_fallback");
    }

    /// Every client's way of saying the call failed in the EVM reads as "not nestable"; node-side
    /// failures, which differ between operators, stay errors.
    #[test]
    fn test_is_evm_failure_separates_execution_from_node_errors() {
        let payload = |code: i64, message: &str| alloy_json_rpc::ErrorPayload {
            code,
            message: message.to_string().into(),
            data: None,
        };
        for (code, message) in [
            (3, "execution reverted"),
            (-32000, "invalid opcode: INVALID"),
            (-32000, "out of gas"),
            (-32000, "stack underflow (0 <=> 1)"),
            (-32000, "invalid jump destination"),
            (-32003, "EVM error: OpcodeNotFound"),
            (-32000, "out of gas: gas required exceeds: 30000000"),
            (-32603, "EVM error InvalidFEOpcode"),
            (-32015, "VM execution error."),
        ] {
            assert!(is_evm_failure(&payload(code, message)), "{code} {message}");
        }
        for (code, message) in [
            (-32000, "header not found"),
            (
                -32000,
                "missing trie node 0f3a (path ) state 0xab is not available",
            ),
            (-32000, "execution aborted (timeout = 5s)"),
            (-32005, "limit exceeded"),
            (429, "Too Many Requests"),
            (-32603, "internal error"),
            (-32603, "Revm error: database error"),
            (
                -32603,
                "Revm error: state for block 0xab reverted by a reorg",
            ),
            (-32603, "Revm error: provider out of gas budget"),
            (-32603, "internal: evm error in node"),
        ] {
            assert!(!is_evm_failure(&payload(code, message)), "{code} {message}");
        }
    }

    /// A default timing set is all zeros, so a phase that did not run reads as no cost rather
    /// than as missing data.
    #[test]
    fn test_default_phase_timings_are_zero() {
        let timings = EncodePhaseTimings::default();
        assert_eq!(timings.trace_fetch, Duration::ZERO);
        assert_eq!(timings.parse, Duration::ZERO);
        assert_eq!(timings.executor_build, Duration::ZERO);
        assert_eq!(timings.prefetch, Duration::ZERO);
        assert_eq!(timings.revm_estimate, Duration::ZERO);
    }

    /// `with_chain_id` must store the supplied value so `build` can bypass the
    /// `eth_chainId` probe.
    #[test]
    fn test_builder_with_chain_id_stores_value() {
        let builder = EvmSketchExecutorBuilder::new().with_chain_id(SEPOLIA_CHAIN_ID);
        assert_eq!(builder.chain_id, Some(SEPOLIA_CHAIN_ID));

        let builder_none = EvmSketchExecutorBuilder::new();
        assert_eq!(builder_none.chain_id, None);
    }

    /// `EvmSketchExecutorCache` must issue `eth_chainId` at most once per RPC
    /// URL regardless of how many distinct block numbers are requested.
    ///
    /// Verified by building executors for two different block numbers on the
    /// same URL and checking that the second build finds a cached chain_id.
    /// (The direct assertion is on the internal `chain_ids` map having exactly
    /// one entry after both builds.)
    #[tokio::test]
    #[ignore = "requires RPC_URL env var"]
    async fn test_chain_id_cached_across_blocks() {
        let rpc_url = std::env::var("RPC_URL").expect("RPC_URL must be set");
        let cache = EvmSketchExecutorCache::new(4);

        let provider = ProviderBuilder::new().connect_http(Url::parse(&rpc_url).unwrap());
        let latest = provider.get_block_number().await.unwrap();

        // Build for two consecutive blocks — chain_id must be fetched only once.
        let _ = cache.get_or_build(&rpc_url, latest).await.unwrap();
        let _ = cache
            .get_or_build(&rpc_url, latest.saturating_sub(1))
            .await
            .unwrap();

        let ids = cache
            .chain_ids
            .lock()
            .expect("chain_id cache mutex poisoned");
        assert_eq!(
            ids.len(),
            1,
            "expected exactly one chain_id cache entry for the URL, got {}",
            ids.len()
        );
        assert!(
            ids.contains_key(&rpc_url),
            "chain_id not cached under the expected key"
        );
    }

    /// Two `get_or_build` calls for the same key must return `Arc`s that point to the
    /// same allocation (i.e. the second call is a cache hit, not a new build).
    #[tokio::test]
    #[ignore = "requires RPC_URL env var"]
    async fn test_executor_cache_hit_returns_same_arc() {
        let rpc_url = std::env::var("RPC_URL").expect("RPC_URL must be set");
        let cache = EvmSketchExecutorCache::new(4);

        // Fetch the latest block number so we have a concrete number to key on.
        let provider = ProviderBuilder::new().connect_http(Url::parse(&rpc_url).unwrap());
        let block_number = provider.get_block_number().await.unwrap();

        let first = cache.get_or_build(&rpc_url, block_number).await.unwrap();
        let second = cache.get_or_build(&rpc_url, block_number).await.unwrap();

        assert!(
            Arc::ptr_eq(&first, &second),
            "second get_or_build must return the cached Arc, not a newly built executor"
        );
    }

    /// A capacity-1 cache must evict the old entry when a new key is inserted,
    /// so a subsequent lookup of the evicted key misses and rebuilds a fresh Arc.
    #[tokio::test]
    #[ignore = "requires RPC_URL env var"]
    async fn test_executor_cache_lru_eviction() {
        let rpc_url = std::env::var("RPC_URL").expect("RPC_URL must be set");
        let cache = EvmSketchExecutorCache::new(1);

        let provider = ProviderBuilder::new().connect_http(Url::parse(&rpc_url).unwrap());
        let block_b = provider.get_block_number().await.unwrap();
        let block_a = block_b.saturating_sub(1);

        // Insert block_a — cache has 1 entry.
        let arc_a1 = cache.get_or_build(&rpc_url, block_a).await.unwrap();
        assert_eq!(cache.len(), 1);

        // Insert block_b — evicts block_a, cache still has 1 entry.
        cache.get_or_build(&rpc_url, block_b).await.unwrap();
        assert_eq!(
            cache.len(),
            1,
            "capacity-1 cache must not grow beyond 1 entry"
        );

        // Re-request block_a — must be a miss, yielding a freshly built Arc.
        let arc_a2 = cache.get_or_build(&rpc_url, block_a).await.unwrap();
        assert!(
            !Arc::ptr_eq(&arc_a1, &arc_a2),
            "block_a Arc must be rebuilt after eviction, not returned from cache"
        );
    }

    #[test]
    fn test_tx_request_to_contract_input() {
        let tx_request = TransactionRequest::default()
            .from(address!("0x0000000000000000000000000000000000000001"))
            .to(address!("0x0000000000000000000000000000000000000002"))
            .input(alloy::rpc::types::TransactionInput::new(bytes!(
                "0x12345678"
            )));

        let input = tx_request_to_contract_input(&tx_request).unwrap();

        assert_eq!(
            input.caller_address,
            address!("0x0000000000000000000000000000000000000001")
        );
        assert_eq!(
            input.contract_address,
            address!("0x0000000000000000000000000000000000000002")
        );
        match input.calldata {
            ContractCalldata::Call(data) => {
                assert_eq!(data, bytes!("0x12345678"));
            }
            _ => panic!("Expected Call calldata"),
        }
    }

    #[test]
    fn test_tx_request_no_to_address() {
        let tx_request = TransactionRequest::default();
        let result = tx_request_to_contract_input(&tx_request);
        assert!(result.is_err());
    }

    /// `SimEnvOpts::spec` must reflect the mainnet hardfork active at the
    /// anchored block. Synthesized headers at known mainnet
    /// Berlin/London/Paris/Shanghai/Cancun heights are fed through the
    /// same `alloy_evm::spec(&EthSpec::mainnet(), ...)` call `sim_env()`
    /// uses; an accidental chainspec swap (e.g. to Sepolia, where these
    /// heights differ) would surface as a wrong `SpecId`.
    #[test]
    fn test_sim_env_spec_derivation_against_mainnet() {
        use alloy_consensus::Header;
        use alloy_evm::eth::spec::EthSpec;
        use revm::primitives::hardfork::SpecId;

        let mainnet = EthSpec::mainnet();

        // Mainnet historical fork heights / timestamps. Hardcoded so the
        // test fails loudly if the chainspec is ever swapped (e.g. for
        // Sepolia, where these heights are different).
        let cases: &[(&str, u64, u64, SpecId)] = &[
            ("Berlin", 12_244_000, 0, SpecId::BERLIN),
            ("London", 12_965_000, 0, SpecId::LONDON),
            ("Paris", 15_537_394, 0, SpecId::MERGE),
            ("Shanghai", 17_034_870, 1_681_338_455, SpecId::SHANGHAI),
            ("Cancun", 19_426_587, 1_710_338_135, SpecId::CANCUN),
        ];

        for &(name, number, timestamp, expected) in cases {
            let header = Header {
                number,
                timestamp,
                ..Default::default()
            };
            let actual = alloy_evm::spec(&mainnet, &header);
            assert_eq!(
                actual, expected,
                "{name} header (block {number}, ts {timestamp}) mapped to {actual:?}, \
                 expected {expected:?} — sim_env() may be using the wrong chainspec",
            );
        }

        // A wildly future timestamp should map to the latest known spec
        // (at least Prague — chainspec library may have rolled forward).
        let future = Header {
            number: 50_000_000,
            timestamp: 5_000_000_000,
            ..Default::default()
        };
        let fut_spec = alloy_evm::spec(&mainnet, &future);
        assert!(
            fut_spec >= SpecId::PRAGUE,
            "future block should map to at least Prague, got {:?}",
            fut_spec
        );
    }

    /// `SimpleRpcDb::storage_ref` must issue `eth_getStorageAt` with its
    /// configured `block_number` as the block tag — the gas estimators rely
    /// on this to anchor reads at block N-1 (pre-block state) rather than
    /// at the post-block state of the anchor itself. A recording
    /// `tower::Service` captures the JSON-RPC params so the block tag can
    /// be asserted directly.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_simple_rpc_db_queries_at_configured_block() {
        use alloy_json_rpc::{RequestPacket, Response, ResponsePacket};
        use alloy_provider::RootProvider;
        use alloy_provider::network::AnyNetwork;
        use alloy_rpc_client::RpcClient;
        use alloy_transport::{TransportError, TransportFut, mock::Asserter};
        use revm::database_interface::DatabaseRef;
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Poll};
        use tower::Service;

        use crate::simple_rpc_db::SimpleRpcDb;
        use alloy::primitives::{U256, address};

        /// A tower::Service that records every JSON-RPC request and pulls
        /// canned responses from an `Asserter`.
        #[derive(Clone)]
        struct RecordingTransport {
            asserter: Asserter,
            requests: Arc<Mutex<Vec<(String, String)>>>,
        }

        impl Service<RequestPacket> for RecordingTransport {
            type Response = ResponsePacket;
            type Error = TransportError;
            type Future = TransportFut<'static>;

            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, req: RequestPacket) -> Self::Future {
                let me = self.clone();
                Box::pin(async move {
                    match req {
                        RequestPacket::Single(r) => {
                            let method = r.method().to_string();
                            let params =
                                r.params().map(|p| p.get().to_string()).unwrap_or_default();
                            me.requests.lock().unwrap().push((method, params));
                            let payload = me.asserter.pop_response().expect("response queue empty");
                            Ok(ResponsePacket::Single(Response {
                                id: r.id().clone(),
                                payload,
                            }))
                        }
                        RequestPacket::Batch(_) => unreachable!("batch not used in this test"),
                    }
                })
            }
        }

        let asserter = Asserter::new();
        // `eth_getStorageAt` returns a 32-byte hex value. Push 0x...42.
        asserter.push_success(&format!("0x{:0>64}", "42"));

        let transport = RecordingTransport {
            asserter,
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let recorded = transport.requests.clone();
        let client = RpcClient::new(transport, true);
        let provider: RootProvider<AnyNetwork> = RootProvider::new(client);

        let db = SimpleRpcDb::new(provider, 99);

        // SimpleRpcDb's storage_ref blocks the current thread; spawn_blocking
        // gives it the worker thread it needs under multi_thread runtime.
        let val = tokio::task::spawn_blocking(move || {
            db.storage_ref(
                address!("0x0000000000000000000000000000000000001234"),
                U256::from(7u64),
            )
        })
        .await
        .expect("join")
        .expect("storage_ref");

        assert_eq!(val, U256::from(0x42u64));

        let reqs = recorded.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1, "expected exactly one RPC call");
        assert_eq!(reqs[0].0, "eth_getStorageAt", "wrong RPC method");
        // 99 = 0x63. Block tag is the third positional param.
        assert!(
            reqs[0].1.contains("\"0x63\""),
            "request params {:?} did not carry block tag 0x63 (=99) — \
             SimpleRpcDb is ignoring its configured block_number, which \
             would defeat N-1 anchoring in the gas estimators",
            reqs[0].1
        );
    }

    /// `chain_id_to_genesis_and_spec` must accept mainnet (1), Sepolia
    /// (11_155_111), and Gnosis (100) and reject anything else. Silently
    /// mapping an unknown chain ID to mainnet would let `sim_env()` derive
    /// the wrong `SpecId` for any non-mainnet target.
    #[test]
    fn test_chain_id_to_genesis_and_spec_supported_and_rejected_chains() {
        use alloy_hardforks::{EthereumHardfork, EthereumHardforks, ForkCondition};

        let (mainnet_genesis, mainnet_spec) =
            chain_id_to_genesis_and_spec(MAINNET_CHAIN_ID).expect("mainnet should be supported");
        assert!(matches!(mainnet_genesis, Genesis::Mainnet));
        // Sanity-check: mainnet activates Cancun at 1_710_338_135. If this
        // drifts the upstream chainspec changed.
        assert_eq!(
            mainnet_spec.ethereum_fork_activation(EthereumHardfork::Cancun),
            ForkCondition::Timestamp(1_710_338_135),
        );

        let (sepolia_genesis, sepolia_spec) =
            chain_id_to_genesis_and_spec(SEPOLIA_CHAIN_ID).expect("sepolia should be supported");
        assert!(matches!(sepolia_genesis, Genesis::Sepolia));
        assert_eq!(
            sepolia_spec.ethereum_fork_activation(EthereumHardfork::Cancun),
            ForkCondition::Timestamp(1_706_655_072),
        );

        let (gnosis_genesis, gnosis_spec) =
            chain_id_to_genesis_and_spec(GNOSIS_CHAIN_ID).expect("gnosis should be supported");
        assert!(matches!(gnosis_genesis, Genesis::Custom(_)));
        assert_eq!(
            gnosis_spec.ethereum_fork_activation(EthereumHardfork::Cancun),
            ForkCondition::Timestamp(1_710_181_820),
        );
        assert_eq!(
            gnosis_spec.ethereum_fork_activation(EthereumHardfork::Prague),
            ForkCondition::Timestamp(1_746_021_820),
        );

        // Holesky (17_000) and Anvil (31_337) must error rather than silently
        // pretending to be mainnet — the wrong chainspec produces wrong
        // hardfork activation, which corrupts gas estimation.
        assert!(chain_id_to_genesis_and_spec(17_000).is_err());
        assert!(chain_id_to_genesis_and_spec(31_337).is_err());
        assert!(chain_id_to_genesis_and_spec(0).is_err());
    }

    /// At a header with a timestamp that falls *between* the Sepolia and
    /// mainnet Cancun activation timestamps, `alloy_evm::spec` must return
    /// different `SpecId`s for the two chains. This pins the fact that
    /// chain selection is load-bearing — picking the wrong `EthSpec` here
    /// would silently misclassify Sepolia headers as Shanghai when they
    /// are already Cancun (or vice versa for the symmetric range).
    #[test]
    fn test_sepolia_spec_diverges_from_mainnet() {
        use alloy_consensus::Header;
        use alloy_evm::eth::spec::EthSpec;
        use revm::primitives::hardfork::SpecId;

        // Sepolia Cancun: 1_706_655_072. Mainnet Cancun: 1_710_338_135.
        // Pick a timestamp strictly inside that window.
        const TS_BETWEEN_SEPOLIA_AND_MAINNET_CANCUN: u64 = 1_708_000_000;

        let header = Header {
            // Block number high enough to be post-Shanghai on both networks.
            number: 18_000_000,
            timestamp: TS_BETWEEN_SEPOLIA_AND_MAINNET_CANCUN,
            ..Default::default()
        };

        let mainnet_spec = alloy_evm::spec(&EthSpec::mainnet(), &header);
        let sepolia_spec = alloy_evm::spec(&EthSpec::sepolia(), &header);

        assert_eq!(
            mainnet_spec,
            SpecId::SHANGHAI,
            "mainnet at ts {} should still be Shanghai (Cancun activates at 1_710_338_135)",
            TS_BETWEEN_SEPOLIA_AND_MAINNET_CANCUN,
        );
        assert_eq!(
            sepolia_spec,
            SpecId::CANCUN,
            "sepolia at ts {} should already be Cancun (activated at 1_706_655_072)",
            TS_BETWEEN_SEPOLIA_AND_MAINNET_CANCUN,
        );
        assert_ne!(
            mainnet_spec, sepolia_spec,
            "specs must differ across chains in the inter-activation window — \
             a hardcoded mainnet EthSpec would silently break Sepolia analysis here",
        );
    }

    /// Sepolia's first Glamsterdam block (11_856_337) has timestamp 1_791_294_816. Mainnet has no
    /// activation scheduled, so the warning must stay silent there until one is.
    #[test]
    fn test_unsupported_hardfork_detects_sepolia_glamsterdam() {
        const SEPOLIA_GLAMSTERDAM: u64 = 1_791_294_816;
        let (_, sepolia) = chain_id_to_genesis_and_spec(SEPOLIA_CHAIN_ID).unwrap();
        let (_, mainnet) = chain_id_to_genesis_and_spec(MAINNET_CHAIN_ID).unwrap();

        assert!(!runs_unsupported_hardfork(
            &sepolia,
            SEPOLIA_GLAMSTERDAM - 1
        ));
        assert!(runs_unsupported_hardfork(&sepolia, SEPOLIA_GLAMSTERDAM));
        assert!(!runs_unsupported_hardfork(&mainnet, SEPOLIA_GLAMSTERDAM));
    }

    /// Gnosis Cancun activated at 1_710_181_820 — ~156 s before mainnet
    /// (1_710_338_135). A header timestamped inside that window must resolve
    /// to CANCUN on Gnosis but SHANGHAI on mainnet, proving that
    /// `gnosis_hardforks()` is wired correctly and is not just an alias for
    /// `EthereumChainHardforks::mainnet()`.
    #[test]
    fn test_gnosis_spec_diverges_from_mainnet() {
        use alloy_consensus::Header;
        use revm::primitives::hardfork::SpecId;

        // Strictly between Gnosis Cancun (1_710_181_820) and mainnet Cancun
        // (1_710_338_135).
        const TS_BETWEEN_GNOSIS_AND_MAINNET_CANCUN: u64 = 1_710_260_000;

        let header = Header {
            number: 33_000_000,
            timestamp: TS_BETWEEN_GNOSIS_AND_MAINNET_CANCUN,
            ..Default::default()
        };

        let (_, gnosis_hardforks) =
            chain_id_to_genesis_and_spec(GNOSIS_CHAIN_ID).expect("gnosis supported");
        let (_, mainnet_hardforks) =
            chain_id_to_genesis_and_spec(MAINNET_CHAIN_ID).expect("mainnet supported");

        let gnosis_spec = alloy_evm::spec(&gnosis_hardforks, &header);
        let mainnet_spec = alloy_evm::spec(&mainnet_hardforks, &header);

        assert_eq!(
            gnosis_spec,
            SpecId::CANCUN,
            "gnosis at ts {} should be CANCUN (activated at 1_710_181_820)",
            TS_BETWEEN_GNOSIS_AND_MAINNET_CANCUN,
        );
        assert_eq!(
            mainnet_spec,
            SpecId::SHANGHAI,
            "mainnet at ts {} should still be SHANGHAI (Cancun activates at 1_710_338_135)",
            TS_BETWEEN_GNOSIS_AND_MAINNET_CANCUN,
        );
    }

    /// `hints_from_state_updates` must always include contract_address (even
    /// with no Store updates), map Store slots to it, add Call targets with
    /// empty slot lists, and produce no entry for logs.
    #[test]
    fn test_hints_from_state_updates() {
        use alloy::primitives::Bytes;

        let contract = address!("0x000000000000000000000000000000000000DEAD");
        let call_target = address!("0x000000000000000000000000000000000000BEEF");
        let slot1 = B256::from(U256::from(1u64));
        let slot2 = B256::from(U256::from(2u64));

        let updates = vec![
            StateUpdate::Store(IStateUpdateTypes::Store {
                slot: slot1,
                value: B256::ZERO,
            }),
            StateUpdate::Store(IStateUpdateTypes::Store {
                slot: slot2,
                value: B256::ZERO,
            }),
            StateUpdate::Call(IStateUpdateTypes::Call {
                target: call_target,
                value: U256::ZERO,
                callargs: Bytes::new(),
                resultHash: alloy::primitives::B256::ZERO,
                gasLimit: alloy::primitives::U256::MAX,
            }),
            StateUpdate::Log0(IStateUpdateTypes::Log0 { data: Bytes::new() }),
        ];

        let hints = hints_from_state_updates(contract, &updates);

        // Both Store slots map to contract_address.
        assert_eq!(hints.get(&contract), Some(&vec![slot1, slot2]));

        // Call target is present with an empty slot list (account-only prefetch).
        assert_eq!(hints.get(&call_target), Some(&vec![]));

        // Log produces no entry — only contract and call_target.
        assert_eq!(hints.len(), 2);
    }

    /// contract_address must be prefetched even when there are no Store updates.
    #[test]
    fn test_hints_from_state_updates_contract_always_present() {
        use alloy::primitives::Bytes;

        let contract = address!("0x000000000000000000000000000000000000DEAD");
        let updates = vec![StateUpdate::Log0(IStateUpdateTypes::Log0 {
            data: Bytes::new(),
        })];

        let hints = hints_from_state_updates(contract, &updates);

        assert_eq!(hints.get(&contract), Some(&vec![]));
        assert_eq!(hints.len(), 1);
    }

    fn mux_fixture_diff() -> serde_json::Value {
        serde_json::json!({
            "pre": {"0x0000000000000000000000000000000000001001": {"storage": {
                "0x0000000000000000000000000000000000000000000000000000000000000001":
                    "0x0000000000000000000000000000000000000000000000000000000000000000"}}},
            "post": {"0x0000000000000000000000000000000000001001": {"storage": {
                "0x0000000000000000000000000000000000000000000000000000000000000001":
                    "0x0000000000000000000000000000000000000000000000000000000000000042"}}}
        })
    }

    fn mux_fixture_frame() -> serde_json::Value {
        serde_json::json!({
            "from": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "to": "0x0000000000000000000000000000000000001001",
            "gas": "0x2dc6c0",
            "gasUsed": "0x5208",
            "input": "0x",
            "value": "0x0",
            "type": "CALL"
        })
    }

    /// A provider answering each request with the next queued response, and the queue.
    fn mux_mock() -> (RootProvider<Ethereum>, alloy_transport::mock::Asserter) {
        let asserter = alloy_transport::mock::Asserter::new();
        let provider = alloy_provider::ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_mocked_client(asserter.clone());
        (provider, asserter)
    }

    /// Queues the two separate tracer answers.
    fn push_separate(asserter: &alloy_transport::mock::Asserter) {
        asserter.push_success(&mux_fixture_diff());
        asserter.push_success(&mux_fixture_frame());
    }

    /// A call the separate tracers show failed is an EVM failure without a struct-log trace.
    #[tokio::test]
    async fn test_a_failed_root_frame_is_an_evm_failure_without_a_struct_log_trace() {
        let (provider, asserter) = mux_mock();
        let mut frame = mux_fixture_frame();
        frame["error"] = "execution reverted".into();
        asserter.push_success(&serde_json::json!({
            "prestateTracer": mux_fixture_diff(),
            "callTracer": frame,
        }));

        let error = try_prestate_net(
            &provider,
            &MuxSupport::default(),
            &TransactionRequest::default(),
            BlockId::latest(),
            address!("0x0000000000000000000000000000000000001001"),
            SimProfile::Chain,
        )
        .await
        .expect_err("the call reverted");

        assert!(
            error.downcast_ref::<EvmFailure>().is_some(),
            "typed as an EVM failure: {error:#}"
        );
        assert!(
            asserter.pop_response().is_none(),
            "no other trace requested"
        );
    }

    fn traced_inputs_fixture() -> TracedInputs {
        TracedInputs {
            caller: address!("0x0000000000000000000000000000000000000c11"),
            calldata: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
            selector: FixedBytes([0xde, 0xad, 0xbe, 0xef]),
            value: U256::ZERO,
            chain_id: 1,
            anchor_block_number: 7,
            anchor_block_hash: B256::repeat_byte(0x77),
            gas_limit: 30_000_000,
            block_gas_limit: 0,
            authorizations: Vec::new(),
        }
    }

    /// An EVM failure carries the inputs it was traced under, and still downcasts as one; any
    /// other error is left alone.
    #[test]
    fn test_an_evm_failure_carries_its_traced_inputs() {
        let inputs = traced_inputs_fixture();
        let failed = with_failed_inputs(
            anyhow::Error::new(EvmFailure::new("reverted")).context("fetching the trace"),
            &inputs,
        );
        assert_eq!(failed_trace_inputs(&failed), Some(&inputs));
        assert!(failed.downcast_ref::<EvmFailure>().is_some(), "{failed:#}");
        assert!(
            failed.to_string().contains("reverted"),
            "the reason survives plain formatting: {failed}"
        );

        let other = with_failed_inputs(anyhow!("timed out"), &inputs);
        assert!(failed_trace_inputs(&other).is_none());
        assert!(
            failed_trace_inputs(&anyhow::Error::new(EvmFailure::new("reverted"))).is_none(),
            "a failure raised without its inputs has none"
        );
    }

    async fn mux_traces(
        provider: &RootProvider<Ethereum>,
        mux: &MuxSupport,
    ) -> Result<(DiffMode, CallFrame)> {
        prestate_diff_and_call_frame(
            provider,
            mux,
            &TransactionRequest::default(),
            BlockId::latest(),
            SimProfile::Chain,
        )
        .await
    }

    /// A provider that rejects `muxTracer` in wording no heuristic knows still yields both frames,
    /// from the two tracers requested separately, and the rejection does not give up on
    /// `muxTracer`: it may have been about the call.
    #[tokio::test]
    async fn test_a_mux_rejection_in_any_wording_falls_back_to_separate_tracers() {
        let (provider, asserter) = mux_mock();
        let mux = MuxSupport::default();
        asserter.push_failure_msg("method not allowed on this plan");
        push_separate(&asserter);

        let (got_diff, got_frame) = mux_traces(&provider, &mux)
            .await
            .expect("the separate tracers answer");

        assert_eq!(
            got_diff,
            serde_json::from_value::<DiffMode>(mux_fixture_diff()).unwrap()
        );
        assert_eq!(
            got_frame,
            serde_json::from_value::<CallFrame>(mux_fixture_frame()).unwrap()
        );
        assert!(!mux.is_paused());
    }

    /// An error the EVM raised would recur on both separate tracers, so it is returned without
    /// executing the failing call twice more.
    #[tokio::test]
    async fn test_an_evm_failure_is_returned_without_falling_back() {
        let (provider, asserter) = mux_mock();
        asserter.push_failure(alloy_json_rpc::ErrorPayload {
            code: 3,
            message: "execution reverted".into(),
            data: None,
        });

        let error = mux_traces(&provider, &MuxSupport::default())
            .await
            .expect_err("the call reverted");

        assert!(
            error
                .to_string()
                .contains("muxTracer debug_trace_call failed"),
            "the mux error itself, not a fallback's: {error}"
        );
        assert!(
            error.to_string().contains("execution reverted"),
            "the reason survives plain formatting: {error}"
        );
        assert!(
            error.downcast_ref::<EvmFailure>().is_some(),
            "typed as an EVM failure: {error:#}"
        );
        assert!(asserter.pop_response().is_none(), "no request was retried");
    }

    /// Any other error may be about the mux, not the call: a tracer timeout its extra hooks tipped
    /// over, or a load-balanced backend that refuses it. So it falls back even on an endpoint that
    /// has already answered a mux.
    #[tokio::test]
    async fn test_a_timeout_falls_back_even_after_mux_succeeded() {
        let (provider, asserter) = mux_mock();
        let mux = MuxSupport::default();
        asserter.push_success(&serde_json::json!({
            "prestateTracer": mux_fixture_diff(),
            "callTracer": mux_fixture_frame(),
        }));
        asserter.push_failure_msg("execution timeout");
        push_separate(&asserter);

        mux_traces(&provider, &mux).await.expect("the mux answers");
        mux_traces(&provider, &mux)
            .await
            .expect("the separate tracers answer after the mux timed out");
        assert!(asserter.pop_response().is_none());
        assert!(!mux.is_paused());
    }

    /// An endpoint that lacks `muxTracer`, or answers it in an unusable shape, is asked for the
    /// separate tracers directly while the pause lasts.
    #[tokio::test]
    async fn test_an_endpoint_that_cannot_mux_is_not_asked_again() {
        for (lacks_mux, answer) in [
            (true, None),
            (
                false,
                Some(serde_json::json!({"prestateTracer": {}, "callTracer": mux_fixture_frame()})),
            ),
        ] {
            let (provider, asserter) = mux_mock();
            let mux = MuxSupport::default();
            match answer {
                Some(malformed) => asserter.push_success(&malformed),
                None => asserter.push_failure_msg("unsupported tracer type"),
            }
            push_separate(&asserter);
            push_separate(&asserter);

            mux_traces(&provider, &mux)
                .await
                .expect("the fallback answers");
            assert!(mux.is_paused(), "lacks_mux={lacks_mux}");
            mux_traces(&provider, &mux)
                .await
                .expect("the separate tracers answer without a mux attempt");
            assert!(asserter.pop_response().is_none());
        }
    }

    /// Rejections in unrecognised wording pause `muxTracer` once they repeat, and an answer in
    /// between starts the count over, so occasional call-specific failures never pause it.
    #[tokio::test]
    async fn test_repeated_rejections_pause_mux_and_an_answer_resets_the_count() {
        let (provider, asserter) = mux_mock();
        let mux = MuxSupport::default();
        for _ in 1..MUX_REJECTIONS_BEFORE_PAUSE {
            asserter.push_failure_msg("Forbidden");
            push_separate(&asserter);
        }
        asserter.push_success(&serde_json::json!({
            "prestateTracer": mux_fixture_diff(),
            "callTracer": mux_fixture_frame(),
        }));
        for _ in 0..MUX_REJECTIONS_BEFORE_PAUSE {
            asserter.push_failure_msg("Forbidden");
            push_separate(&asserter);
        }
        push_separate(&asserter);

        for _ in 1..MUX_REJECTIONS_BEFORE_PAUSE {
            mux_traces(&provider, &mux).await.unwrap();
        }
        mux_traces(&provider, &mux).await.expect("the mux answers");
        assert!(!mux.is_paused(), "an answer starts the count over");
        for _ in 0..MUX_REJECTIONS_BEFORE_PAUSE {
            mux_traces(&provider, &mux).await.unwrap();
        }
        assert!(mux.is_paused());
        mux_traces(&provider, &mux)
            .await
            .expect("the separate tracers answer without a mux attempt");
        assert!(asserter.pop_response().is_none());
    }

    /// A pause ends, so an endpoint that gains `muxTracer` is used again without a restart.
    #[tokio::test]
    async fn test_a_paused_endpoint_is_asked_again_once_the_pause_ends() {
        let (provider, asserter) = mux_mock();
        let mux = MuxSupport::with_pause(Duration::ZERO);
        asserter.push_failure_msg("unsupported tracer type");
        push_separate(&asserter);
        asserter.push_success(&serde_json::json!({
            "prestateTracer": mux_fixture_diff(),
            "callTracer": mux_fixture_frame(),
        }));

        mux_traces(&provider, &mux)
            .await
            .expect("the fallback answers");
        mux_traces(&provider, &mux)
            .await
            .expect("the mux is asked again and answers");
        assert!(asserter.pop_response().is_none());
    }

    /// The local replay is paused after a few failed environment probes in a row, and an answer
    /// in between starts the count again.
    #[test]
    fn test_repeated_probe_failures_pause_the_replay() {
        let support = MuxSupport::default();
        for _ in 1..REPLAY_PROBE_FAILURES_BEFORE_PAUSE {
            assert!(!support.probe_failed());
        }
        support.probe_answered();
        for _ in 1..REPLAY_PROBE_FAILURES_BEFORE_PAUSE {
            assert!(!support.probe_failed());
        }
        assert!(!support.replay_is_paused());
        assert!(
            support.probe_failed(),
            "one failure too many pauses the replay"
        );
        assert!(support.replay_is_paused());
        assert!(!support.is_paused(), "the mux is paused separately");
    }

    /// End-to-end coverage of the extraction dispatcher and the `rpc` tracer helpers against a
    /// real node, rather than synthetic tracer output.
    ///
    /// Every test here is `#[ignore]`d because they spawn a local `anvil`: `evmsketch` is a
    /// workspace default member, so otherwise a plain `cargo test` would hard-fail for any
    /// contributor without foundry installed. `#[ignore]` rather than a `#[cfg(feature)]` gate so
    /// the code still compiles — and therefore still gets linted — in the default build; a feature
    /// that guards only test code buys nothing but a configuration clippy cannot see. CI runs them
    /// via a dedicated step.
    mod anvil_integration {
        use super::*;
        use gas_analyzer_core::UNBOUNDED_PAYLOAD_GAS_BUDGET;
        use gas_analyzer_rpc::{
            get_call_frame_from_call, get_preceding_transactions, get_prestate_diff_from_call,
            get_trace_from_call,
        };

        // ========================================================================
        // Hybrid prestate/struct-log extraction — anvil integration tests
        //
        // These spawn a local `anvil` (installed in CI via foundry-toolchain) and
        // exercise the REAL tracers end-to-end: the prestate fast path and the
        // struct-log path are run against the same deployed bytecode and their
        // outputs compared. Contracts are hand-assembled runtime bytecode set via
        // `anvil_setCode` — no solc/forge build step.
        // ========================================================================

        // ========================================================================
        // Nested settlement — the nested-chain example contracts from solidity-sdk
        // (`NestedRouter` → `NestedVault` → `NestedLedger`), deployed from their
        // creation bytecode (`tests/fixtures/nested/*.hex`, `forge inspect <C> bytecode`).
        // ========================================================================

        const DEV: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
        const AVS: Address = address!("0x0000000000000000000000000000000000000a75");

        pub(super) fn word_u(v: u64) -> [u8; 32] {
            U256::from(v).to_be_bytes()
        }

        pub(super) fn word_a(a: Address) -> [u8; 32] {
            let mut w = [0u8; 32];
            w[12..].copy_from_slice(a.as_slice());
            w
        }

        async fn deploy(
            provider: &RootProvider<Ethereum>,
            creation_hex: &str,
            args: &[[u8; 32]],
        ) -> Address {
            let mut data = alloy::hex::decode(creation_hex.trim()).expect("valid creation hex");
            for word in args {
                data.extend_from_slice(word);
            }
            let tx = serde_json::json!({
                "from": DEV,
                "data": format!("0x{}", alloy::hex::encode(data)),
                "gas": "0x1c9c380",
            });
            let hash: B256 = provider
                .raw_request("eth_sendTransaction".into(), (tx,))
                .await
                .expect("eth_sendTransaction");
            let mut receipt = serde_json::Value::Null;
            for _ in 0..100 {
                receipt = provider
                    .raw_request("eth_getTransactionReceipt".into(), (hash,))
                    .await
                    .expect("eth_getTransactionReceipt");
                if !receipt.is_null() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!(receipt["status"], "0x1", "deployment reverted: {receipt}");
            receipt["contractAddress"]
                .as_str()
                .unwrap_or_else(|| panic!("no contract address in {receipt}"))
                .parse()
                .expect("an address")
        }

        struct NestedChain {
            registry: Address,
            ledger: Address,
            vault: Address,
            router: Address,
        }

        async fn deploy_registry(provider: &RootProvider<Ethereum>) -> Address {
            deploy(
                provider,
                include_str!("../tests/fixtures/nested/SchnorrStakeRegistry.hex"),
                &[word_u(2), word_u(3), word_a(DEV), word_u(0)],
            )
            .await
        }

        /// `vault_registry` lets a test give the vault a different registry from the router.
        async fn deploy_chain(
            provider: &RootProvider<Ethereum>,
            rounds: u64,
            vault_registry: Option<Address>,
        ) -> NestedChain {
            let registry = deploy_registry(provider).await;
            let ledger = deploy(
                provider,
                include_str!("../tests/fixtures/nested/NestedLedger.hex"),
                &[word_a(AVS), word_a(registry), word_u(rounds)],
            )
            .await;
            let vault = deploy(
                provider,
                include_str!("../tests/fixtures/nested/NestedVault.hex"),
                &[
                    word_a(AVS),
                    word_a(vault_registry.unwrap_or(registry)),
                    word_a(ledger),
                ],
            )
            .await;
            let router = deploy(
                provider,
                include_str!("../tests/fixtures/nested/NestedRouter.hex"),
                &[word_a(AVS), word_a(registry), word_a(vault)],
            )
            .await;
            NestedChain {
                registry,
                ledger,
                vault,
                router,
            }
        }

        /// `NestedRouter.process(user, weights)`.
        pub(super) fn process_request(router: Address, weights: u64) -> TransactionRequest {
            let mut data = vec![0x9c, 0x6e, 0xfc, 0x5a];
            data.extend_from_slice(&word_a(address!(
                "0x000000000000000000000000000000000000beef"
            )));
            data.extend_from_slice(&word_u(0x40));
            data.extend_from_slice(&word_u(weights));
            for i in 0..weights {
                data.extend_from_slice(&word_u(i * 7 + 3));
            }
            call_request(router).input(Bytes::from(data).into())
        }

        /// Nests every eligible callee, so the splitting tests can use a small, fast workload;
        /// the cost model is exercised by `test_cheap_callees_stay_calls` and the core tests.
        const FREE_NESTING: NestingCostModel = NestingCostModel {
            frame_overhead_gas: 0,
            witness_byte_gas: 0,
            witness_byte_gas_per_level: 0,
        };

        async fn frame_tree(
            anvil: &LocalAnvil,
            request: TransactionRequest,
            cost: &NestingCostModel,
        ) -> EncodedFrameTree {
            let block = anvil
                .provider()
                .get_block_number()
                .await
                .expect("block number");
            call_to_frame_tree_with_evmsketch(
                &EvmSketchExecutorCache::new(1),
                &anvil.url,
                request,
                block,
                StateEncoding::Canonical,
                SimProfile::Chain,
                cost,
            )
            .await
            .expect("frame tree")
        }

        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_nested_chain_splits_into_one_frame_per_consumer() {
            let anvil = spawn_as_sepolia().await;
            let chain = deploy_chain(&anvil.provider(), 5, None).await;
            let tree = frame_tree(&anvil, process_request(chain.router, 5), &FREE_NESTING).await;

            let targets: Vec<Address> = tree.frames.iter().map(|f| f.target).collect();
            assert_eq!(targets, vec![chain.router, chain.vault, chain.ledger]);
            assert_eq!(tree.frames[0].children, vec![1]);
            assert_eq!(tree.frames[1].children, vec![2]);
            assert_eq!(tree.frames[1].caller, chain.router);
            assert_eq!(tree.frames[2].caller, chain.vault);
            for frame in &tree.frames {
                assert_eq!(frame.transition_index, Some(U256::ZERO));
            }
            assert_eq!(
                tree.counter_moves,
                [chain.router, chain.vault, chain.ledger]
                    .into_iter()
                    .collect()
            );
            assert!(
                tree.frames[0]
                    .updates
                    .iter()
                    .any(|u| matches!(u, StateUpdate::Nested(n) if n.target == chain.vault))
            );

            assert_eq!(
                tree.inputs.selector,
                FixedBytes::from([0x9c, 0x6e, 0xfc, 0x5a])
            );
            let anchor = anvil
                .provider()
                .get_block_by_number(tree.inputs.anchor_block_number.into())
                .await
                .expect("anchor block")
                .expect("anchor block exists");
            assert_eq!(tree.inputs.anchor_block_hash, anchor.header.hash);
            let encoded = tree.encode(1_000).expect("encodable tree");
            assert_eq!(encoded.inputs_hash, tree.inputs_hash());
            assert_eq!(encoded.leaves.len(), 4);
            assert_eq!(encoded.root_children.len(), 1);
            let _ = chain.registry;
        }

        /// An executor cached for a block that is then reorged out is rebuilt at the canonical
        /// block, and a lookup by the orphaned hash fails rather than serving either state.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_executor_lookup_by_hash_survives_a_reorg() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let hash_of = |number: u64| {
                let provider = provider.clone();
                async move {
                    provider
                        .get_block_by_number(BlockNumberOrTag::Number(number))
                        .await
                        .expect("block")
                        .expect("block exists")
                        .header
                        .hash
                }
            };
            let mine_at = |timestamp: u64| {
                let provider = provider.clone();
                async move {
                    let _: serde_json::Value = provider
                        .raw_request(
                            "evm_mine".into(),
                            (serde_json::json!({ "timestamp": timestamp }),),
                        )
                        .await
                        .expect("evm_mine");
                }
            };

            let start = provider.get_block_number().await.expect("block number");
            let snapshot: U256 = provider
                .raw_request("evm_snapshot".into(), ())
                .await
                .expect("evm_snapshot");
            mine_at(2_000_000_000).await;
            let number = start + 1;
            let orphaned = hash_of(number).await;

            let cache = EvmSketchExecutorCache::new(2);
            let (_, cold) = cache
                .get_or_build_at_hash_timed(&anvil.url, number, orphaned)
                .await
                .expect("build at the first block");
            assert!(!cold.cache_hit);
            let (_, warm) = cache
                .get_or_build_at_hash_timed(&anvil.url, number, orphaned)
                .await
                .expect("cached");
            assert!(warm.cache_hit);

            // Reorg: the same height, mined again at a different time.
            let _: bool = provider
                .raw_request("evm_revert".into(), (snapshot,))
                .await
                .expect("evm_revert");
            mine_at(2_000_000_100).await;
            let canonical = hash_of(number).await;
            assert_ne!(canonical, orphaned, "the reorg replaced the block");

            // A lookup by number alone can't tell: it still serves the orphaned executor...
            let (by_number, _) = cache
                .get_or_build_timed(&anvil.url, number)
                .await
                .expect("by number");
            assert_eq!(by_number.anchor_block_hash(), orphaned);

            let (executor, after) = cache
                .get_or_build_at_hash_timed(&anvil.url, number, canonical)
                .await
                .expect("rebuilt at the canonical block");
            assert!(!after.cache_hit, "the orphaned executor is not reused");
            assert_eq!(executor.anchor_block_hash(), canonical);
            // ...until a lookup by hash has seen it orphaned and replaced it.
            let (by_number, hit) = cache
                .get_or_build_timed(&anvil.url, number)
                .await
                .expect("by number");
            assert!(hit.cache_hit);
            assert_eq!(by_number.anchor_block_hash(), canonical);

            let Err(err) = cache
                .get_or_build_at_hash_timed(&anvil.url, number, orphaned)
                .await
            else {
                panic!("the orphaned block can't be built anymore");
            };
            assert!(err.to_string().contains("is not at"), "{err}");

            // A stale lookup leaves the node's current block cached, never the orphaned one.
            let (cached, again) = cache
                .get_or_build_at_hash_timed(&anvil.url, number, canonical)
                .await
                .expect("still cached");
            assert!(again.cache_hit, "the canonical block stays cached");
            assert_eq!(cached.anchor_block_hash(), canonical);
        }

        /// The inputs hash commits to everything the trace ran under, not just caller, anchor
        /// and calldata: the request's own gas under `Chain` (or, without one, the anchor block's
        /// limit, capped by EIP-7825), the profile's pinned limits under
        /// `Unbounded` (whatever gas the request set), and the request's EIP-7702
        /// authorizations, field for field and in signed order.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_frame_tree_commits_its_trace_environment() {
            use alloy::eips::eip7702::Authorization as Eip7702Authorization;
            use alloy_signer::SignerSync;
            use gas_analyzer_core::nested::{Authorization, authorizations_hash, inputs_hash};
            use gas_analyzer_core::sim_profile::{
                UNBOUNDED_BLOCK_GAS_LIMIT, UNBOUNDED_TX_GAS_LIMIT,
            };

            let anvil = spawn_as_sepolia_with(&["--disable-block-gas-limit"]).await;
            let chain = deploy_chain(&anvil.provider(), 5, None).await;
            let block = anvil
                .provider()
                .get_block_number()
                .await
                .expect("block number");
            let cache = EvmSketchExecutorCache::new(1);
            let tree_under = |request: TransactionRequest, profile: SimProfile| {
                let (cache, url) = (&cache, anvil.url.clone());
                async move {
                    call_to_frame_tree_with_evmsketch(
                        cache,
                        url,
                        request,
                        block,
                        StateEncoding::Canonical,
                        profile,
                        &FREE_NESTING,
                    )
                    .await
                    .expect("frame tree")
                }
            };
            let request = process_request(chain.router, 5);
            assert_eq!(
                request.gas,
                Some(3_000_000),
                "call_request sets a gas limit"
            );

            // Chain: the request's own gas, the block's own limit, no authorizations.
            let chain_tree = tree_under(request.clone(), SimProfile::Chain).await;
            assert_eq!(chain_tree.inputs.gas_limit, 3_000_000);
            assert_eq!(chain_tree.inputs.block_gas_limit, 0);
            assert!(chain_tree.inputs.authorizations.is_empty());
            assert_eq!(
                chain_tree.inputs_hash(),
                inputs_hash(
                    chain_tree.inputs.caller,
                    block,
                    chain_tree.inputs.anchor_block_hash,
                    chain_tree.inputs.calldata_hash(),
                    3_000_000,
                    0,
                    B256::ZERO,
                )
            );

            // Chain with no request gas is traced under, and commits, the anchor block's limit
            // capped by EIP-7825 (Sepolia is past Osaka), never the node's own default.
            let anchor_gas_limit = anvil
                .provider()
                .get_block_by_number(BlockNumberOrTag::Number(block))
                .await
                .expect("anchor block")
                .expect("anchor block exists")
                .header
                .gas_limit;
            let mut ungassed = request.clone();
            ungassed.gas = None;
            let ungassed_tree = tree_under(ungassed, SimProfile::Chain).await;
            assert_eq!(
                ungassed_tree.inputs.gas_limit,
                anchor_gas_limit.min(1 << 24)
            );
            assert_ne!(ungassed_tree.inputs.gas_limit, 0);
            assert_ne!(ungassed_tree.inputs_hash(), chain_tree.inputs_hash());

            // Chain refuses request gas over EIP-7825's cap (Sepolia is past Osaka): the node
            // would clamp or refuse it, so the trace couldn't run under what's committed.
            let mut overgassed = request.clone();
            overgassed.gas = Some((1 << 24) + 1);
            let refused = call_to_frame_tree_with_evmsketch(
                &cache,
                anvil.url.clone(),
                overgassed.clone(),
                block,
                StateEncoding::Canonical,
                SimProfile::Chain,
                &FREE_NESTING,
            )
            .await;
            let Err(err) = refused else {
                panic!("over-cap request gas is refused under Chain");
            };
            assert!(err.to_string().contains("one transaction may use"), "{err}");

            // Unbounded pins its own limits, so the same request is fine there.
            let lifted_tree = tree_under(overgassed, SimProfile::Unbounded).await;
            assert_eq!(lifted_tree.inputs.gas_limit, UNBOUNDED_TX_GAS_LIMIT);

            // Unbounded: the pinned limits replace the request's gas.
            let unbounded_tree = tree_under(request.clone(), SimProfile::Unbounded).await;
            assert_eq!(unbounded_tree.inputs.gas_limit, UNBOUNDED_TX_GAS_LIMIT);
            assert_eq!(
                unbounded_tree.inputs.block_gas_limit,
                UNBOUNDED_BLOCK_GAS_LIMIT
            );
            assert_eq!(unbounded_tree.frames.len(), chain_tree.frames.len());
            assert_ne!(unbounded_tree.inputs_hash(), chain_tree.inputs_hash());

            // EIP-7702: an authorization from an account the call never touches leaves the trace
            // alone but is still committed, exactly as signed.
            let signer = alloy_signer_local::PrivateKeySigner::from_bytes(&B256::repeat_byte(0x42))
                .expect("signer");
            let auths: Vec<_> = [7u64, 8]
                .into_iter()
                .map(|nonce| {
                    let auth = Eip7702Authorization {
                        chain_id: U256::from(SEPOLIA_CHAIN_ID),
                        address: address!("0x00000000000000000000000000000000de1e6a7e"),
                        nonce,
                    };
                    let sig = signer.sign_hash_sync(&auth.signature_hash()).expect("sign");
                    auth.into_signed(sig)
                })
                .collect();
            let mut delegating = request.clone();
            delegating.authorization_list = Some(auths.clone());
            let delegated_tree = tree_under(delegating, SimProfile::Chain).await;
            let expected: Vec<Authorization> = auths
                .iter()
                .map(|a| Authorization {
                    chainId: U256::from(SEPOLIA_CHAIN_ID),
                    delegate: address!("0x00000000000000000000000000000000de1e6a7e"),
                    nonce: a.nonce,
                    yParity: a.y_parity(),
                    r: a.r(),
                    s: a.s(),
                })
                .collect();
            assert_eq!(delegated_tree.inputs.authorizations, expected);
            assert_eq!(delegated_tree.inputs.gas_limit, 3_000_000);
            assert_eq!(
                delegated_tree.inputs_hash(),
                inputs_hash(
                    delegated_tree.inputs.caller,
                    block,
                    delegated_tree.inputs.anchor_block_hash,
                    delegated_tree.inputs.calldata_hash(),
                    3_000_000,
                    0,
                    authorizations_hash(&expected),
                )
            );
            assert_ne!(delegated_tree.inputs_hash(), chain_tree.inputs_hash());

            // Every variant still encodes into a settleable tree bound to its own commitment.
            for tree in [
                &chain_tree,
                &ungassed_tree,
                &unbounded_tree,
                &delegated_tree,
            ] {
                let encoded = tree.encode(1_000).expect("encodable tree");
                assert_eq!(encoded.inputs_hash, tree.inputs_hash());
                assert_eq!(tree.inputs.value, U256::ZERO, "traced with no value");
            }
        }

        /// A mined transaction's hash, for the historical (`debug_traceTransaction`) path.
        async fn send(provider: &RootProvider<Ethereum>, request: TransactionRequest) -> B256 {
            let to = match request.to {
                Some(TxKind::Call(to)) => to,
                _ => panic!("a call request"),
            };
            let data = request.input.input().cloned().unwrap_or_default();
            let tx = serde_json::json!({
                "from": DEV,
                "to": to,
                "data": data,
                "gas": "0x1c9c380",
            });
            let hash: B256 = provider
                .raw_request("eth_sendTransaction".into(), (tx,))
                .await
                .expect("eth_sendTransaction");
            for _ in 0..100 {
                if provider
                    .get_transaction_receipt(hash)
                    .await
                    .expect("receipt")
                    .is_some()
                {
                    return hash;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("{hash} was never mined");
        }

        /// A mined transaction priced as if some of the contracts it calls had integrated the SDK.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_historical_transaction_priced_with_an_owned_set() {
            let anvil = spawn_as_sepolia_with(&["--steps-tracing"]).await;
            let provider = anvil.provider();
            let chain = deploy_chain(&provider, 5, None).await;
            let hash = send(&provider, process_request(chain.router, 5)).await;
            let receipt = provider
                .get_transaction_receipt(hash)
                .await
                .expect("receipt")
                .expect("mined");
            let trace = gas_analyzer_rpc::get_tx_trace(&provider, hash, receipt.status())
                .await
                .expect("historical trace");
            let split = |owned: &[Address]| {
                gas_analyzer_core::nested::compute_frame_tree_hypothetical(
                    trace.clone(),
                    chain.router,
                    &owned.iter().copied().collect(),
                    &FREE_NESTING,
                )
                .expect("frame tree")
            };

            let behind_a_foreign_vault = split(&[chain.ledger]);
            assert_eq!(
                behind_a_foreign_vault.frames.len(),
                1,
                "the ledger runs inside the vault's call"
            );

            let tree = split(&[chain.vault, chain.ledger]);
            let targets: Vec<Address> = tree.frames.iter().map(|f| f.target).collect();
            assert_eq!(targets, vec![chain.router, chain.vault, chain.ledger]);

            let block = receipt.block_number.expect("block");
            let gk = GasKillerEvmSketchDefault::builder(anvil.url.parse().expect("url"))
                .at_block(BlockNumberOrTag::Number(block))
                .build()
                .await
                .expect("estimator");
            let gas = gk
                .estimate_frame_tree_gas_with_preceding(
                    &tree.frames,
                    DEV,
                    &[],
                    OriginalTx::default(),
                    &FREE_NESTING,
                )
                .expect("priced");
            assert_eq!(gas.frame_gas.len(), 3);
            assert!(
                gas.frame_gas
                    .iter()
                    .all(|g| *g > gas_analyzer_core::BASE_TX_COST)
            );
            let children: u64 = gas.frame_gas[1..]
                .iter()
                .map(|g| g - gas_analyzer_core::BASE_TX_COST)
                .sum();
            assert_eq!(
                gas.total,
                gas.frame_gas[0] + children,
                "one base cost for the whole tree"
            );
        }

        /// Railgun's relay reverts below a minimum `tx.gasprice`, so a replay at the default of 0
        /// fails where the original succeeded.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_historical_replay_runs_at_the_original_gas_price() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let gate = Address::repeat_byte(0x6a);
            // if GASPRICE < 1 gwei: REVERT
            set_code(
                &provider,
                gate,
                hex_code("63 3b9aca00 3a 10 600b 57 00 5b 6000 80 fd"),
            )
            .await;
            // The estimator reads state at the block before its anchor.
            for _ in 0..2 {
                let _: serde_json::Value = provider
                    .raw_request("evm_mine".into(), ())
                    .await
                    .expect("evm_mine");
            }
            let block = provider.get_block_number().await.expect("block number");
            let gk = GasKillerEvmSketchDefault::builder(anvil.url.parse().expect("url"))
                .at_block(BlockNumberOrTag::Number(block))
                .build()
                .await
                .expect("estimator");
            let updates = [StateUpdate::Call(IStateUpdateTypes::Call {
                target: gate,
                value: U256::ZERO,
                callargs: Bytes::new(),
                resultHash: alloy::primitives::B256::ZERO,
                gasLimit: alloy::primitives::U256::MAX,
            })];
            let replay_at = |gas_price| {
                gk.estimate_state_changes_gas_with_preceding(
                    Address::repeat_byte(0xc0),
                    DEV,
                    &updates,
                    &[],
                    OriginalTx {
                        value: U256::ZERO,
                        gas_price,
                    },
                )
            };

            assert!(replay_at(0).is_err(), "the gate rejects a zero gas price");
            replay_at(1_000_000_000).expect("the gate admits the original gas price");
        }

        /// `GAS` (`gasleft()`) in a replayed preceding tx reads what it read on chain (#50).
        ///
        /// A contract that branches on `gasleft()`, or forwards it to a sub-call, only replays
        /// faithfully if every opcode before the `GAS` costs what it cost on chain. The costs
        /// that depend on state are storage writes, priced by the slot's current value, so the
        /// replay must start from the real pre-block state rather than an empty one.
        ///
        /// The probe writes a slot seeded non-zero, then records `gasleft()`. On chain that
        /// write modifies an existing value; from empty state it would create one and cost
        /// 17,100 gas more, shifting the recorded `gasleft()`.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_preceding_replay_reproduces_gasleft() {
            use revm::database::EmptyDB;
            use revm::database_interface::DatabaseRef;
            use revm::state::{AccountInfo, Bytecode};

            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let probe = Address::repeat_byte(0x5a);
            // SSTORE(0, 1); SSTORE(1, GAS); STOP
            let probe_code = hex_code("6001600055 5a600155 00");
            set_code(&provider, probe, probe_code.clone()).await;
            set_storage(&provider, probe, B256::ZERO, B256::with_last_byte(5)).await;
            // The estimator reads state at the block before its anchor.
            for _ in 0..2 {
                let _: serde_json::Value = provider
                    .raw_request("evm_mine".into(), ())
                    .await
                    .expect("evm_mine");
            }

            // Mine the probe call and a filler transfer in one block, so the probe call is a
            // preceding tx of the filler.
            let _: serde_json::Value = provider
                .raw_request("evm_setAutomine".into(), (false,))
                .await
                .expect("evm_setAutomine");
            let send = |to: Address, gas: u64| {
                let provider = provider.clone();
                async move {
                    let tx = serde_json::json!({
                        "from": DEV,
                        "to": to,
                        "gas": format!("0x{gas:x}"),
                    });
                    let hash: B256 = provider
                        .raw_request("eth_sendTransaction".into(), (tx,))
                        .await
                        .expect("eth_sendTransaction");
                    hash
                }
            };
            let probe_hash = send(probe, 100_000).await;
            let filler_hash = send(Address::repeat_byte(0xf1), 21_000).await;
            let _: serde_json::Value = provider
                .raw_request("evm_mine".into(), ())
                .await
                .expect("evm_mine");

            let receipt = |hash: B256| {
                let provider = provider.clone();
                async move {
                    provider
                        .get_transaction_receipt(hash)
                        .await
                        .expect("eth_getTransactionReceipt")
                        .unwrap_or_else(|| panic!("{hash} was not mined"))
                }
            };
            let probe_receipt = receipt(probe_hash).await;
            let filler_receipt = receipt(filler_hash).await;
            assert!(probe_receipt.status(), "the probe call reverted");
            let block = probe_receipt.block_number.expect("a block number");
            assert_eq!(filler_receipt.block_number, Some(block));
            assert_eq!(probe_receipt.transaction_index, Some(0));
            assert_eq!(filler_receipt.transaction_index, Some(1));

            let on_chain = provider
                .get_storage_at(probe, U256::from(1))
                .block_id(BlockId::number(block))
                .await
                .expect("eth_getStorageAt");
            assert!(!on_chain.is_zero(), "the probe recorded gasleft()");

            let preceding = get_preceding_transactions(&provider, block, 1)
                .await
                .expect("preceding transactions");
            assert_eq!(preceding.len(), 1);

            let gk = GasKillerEvmSketchDefault::builder(anvil.url.parse().expect("url"))
                .at_block(BlockNumberOrTag::Number(block))
                .build()
                .await
                .expect("estimator");
            let (replayed_db, sim_env) = gk
                .state_after_preceding(
                    &preceding,
                    OriginalTx {
                        value: U256::ZERO,
                        gas_price: 0,
                    },
                )
                .expect("replay");
            let replayed = replayed_db
                .storage_ref(probe, U256::from(1))
                .expect("storage read");
            assert_eq!(
                replayed, on_chain,
                "gasleft() in the replayed probe call differs from chain"
            );

            // Control: the same replay from empty state misprices the first write, so the test
            // fails if the replay ever stops reading the real pre-block state.
            let mut empty_db = CacheDB::new(EmptyDB::default());
            empty_db.insert_account_info(
                probe,
                AccountInfo::from_bytecode(Bytecode::new_raw(probe_code)),
            );
            gas_analyzer_estimator::replay_preceding_transactions(
                &mut empty_db,
                &preceding,
                &sim_env,
            )
            .expect("replay from empty state");
            let from_empty = empty_db
                .storage_ref(probe, U256::from(1))
                .expect("storage read");
            assert_eq!(
                on_chain - from_empty,
                U256::from(17_100),
                "from empty state the 5 -> 1 write is priced as 0 -> 1 (22,100 vs 5,000 gas)"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_callee_on_another_registry_stays_a_call() {
            let anvil = spawn_as_sepolia().await;
            let other_registry = deploy_registry(&anvil.provider()).await;
            let chain = deploy_chain(&anvil.provider(), 5, Some(other_registry)).await;
            let tree = frame_tree(&anvil, process_request(chain.router, 5), &FREE_NESTING).await;

            assert_eq!(tree.frames.len(), 1);
            assert!(
                tree.frames[0]
                    .updates
                    .iter()
                    .any(|u| matches!(u, StateUpdate::Call(c) if c.target == chain.vault))
            );
            assert!(tree.counter_moves.contains(&chain.vault));
            assert!(
                tree.counter_moves.contains(&chain.ledger),
                "pinned even though it runs natively"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_cheap_callees_stay_calls() {
            let anvil = spawn_as_sepolia().await;
            let chain = deploy_chain(&anvil.provider(), 1, None).await;
            let tree = frame_tree(
                &anvil,
                process_request(chain.router, 1),
                &gas_analyzer_core::nested::NESTING_COST_MODEL_V1,
            )
            .await;
            assert_eq!(
                tree.frames.len(),
                1,
                "nesting a near-empty frame costs more than running it"
            );
        }

        /// Probing every callee reaches arbitrary contracts; one that halts outside a revert
        /// (`INVALID`, an out-of-gas loop, a stack underflow) is simply not a nestable consumer.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_a_callee_that_halts_is_not_nestable() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let block = BlockId::Number(BlockNumberOrTag::Latest);
            for (i, code) in [bytes!("fe"), bytes!("5b600056"), bytes!("01")]
                .into_iter()
                .enumerate()
            {
                let callee = Address::with_last_byte(0xe0 + i as u8);
                set_code(&provider, callee, code.clone()).await;
                let registry = nested_registry(&provider, callee, block)
                    .await
                    .unwrap_or_else(|e| panic!("probing {code} failed the run: {e:#}"));
                assert_eq!(registry, None, "{code}");
            }
        }

        /// The probe runs with its own gas, not the node's cap, so every operator reads the same.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; run with --ignored"]
        async fn test_the_probe_runs_with_fixed_gas() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let callee = Address::with_last_byte(0xe9);
            // Returns `gasleft() < NESTABILITY_PROBE_GAS` for any call.
            set_code(&provider, callee, bytes!("5a620f42401160005260206000f3")).await;
            assert_eq!(NESTABILITY_PROBE_GAS, 1_000_000);
            let registry = nested_registry(&provider, callee, BlockId::latest())
                .await
                .unwrap();
            assert_eq!(registry, Some(Address::with_last_byte(1)));
        }

        /// A local anvil instance on an OS-assigned free port, killed on drop.
        struct LocalAnvil {
            child: std::process::Child,
            url: String,
        }

        impl LocalAnvil {
            async fn spawn() -> LocalAnvil {
                Self::spawn_with(&[]).await
            }

            /// Spawn with extra anvil flags — e.g. `--disable-block-gas-limit`, which the
            /// unbounded-profile tests need so `debug_traceCall` honors the lifted tx gas limit
            /// instead of clamping to the 30M default.
            ///
            /// Pinned to Osaka unless `extra_args` names a `--hardfork`, so gas figures don't move
            /// with the installed foundry's default fork (CI pins 1.8.5; local installs drift).
            async fn spawn_with(extra_args: &[&str]) -> LocalAnvil {
                // Grab a free port, release it, and hand it to anvil. The tiny
                // reuse window is acceptable for tests.
                let port = std::net::TcpListener::bind("127.0.0.1:0")
                    .expect("bind to pick a free port")
                    .local_addr()
                    .expect("local_addr")
                    .port();
                let child = std::process::Command::new("anvil")
                    .args(["--port", &port.to_string(), "--silent"])
                    .args(extra_args)
                    .args(if extra_args.contains(&"--hardfork") {
                        &[][..]
                    } else {
                        &["--hardfork", "osaka"][..]
                    })
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .expect(
                        "failed to spawn `anvil` — these tests need foundry \
                     (https://getfoundry.sh) on PATH; CI installs it via foundry-toolchain",
                    );
                let anvil = LocalAnvil {
                    child,
                    url: format!("http://127.0.0.1:{port}"),
                };
                let provider = anvil.provider();
                let mut last_err = None;
                for _ in 0..100 {
                    match provider.get_chain_id().await {
                        Ok(_) => return anvil,
                        // Yield to the runtime instead of blocking the executor thread.
                        Err(e) => last_err = Some(e),
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                // stdout/stderr are suppressed, so surface the last probe error.
                panic!("anvil did not become ready within 5s; last error: {last_err:?}");
            }

            fn provider(&self) -> RootProvider<Ethereum> {
                RootProvider::<Ethereum>::new_http(Url::parse(&self.url).expect("valid url"))
            }
        }

        impl Drop for LocalAnvil {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        async fn set_code(provider: &RootProvider<Ethereum>, addr: Address, code: Bytes) {
            let _: serde_json::Value = provider
                .raw_request("anvil_setCode".into(), (addr, code))
                .await
                .expect("anvil_setCode");
        }

        async fn set_storage(
            provider: &RootProvider<Ethereum>,
            addr: Address,
            slot: B256,
            value: B256,
        ) {
            let _: serde_json::Value = provider
                .raw_request("anvil_setStorageAt".into(), (addr, slot, value))
                .await
                .expect("anvil_setStorageAt");
        }

        /// A `debug_traceCall` request from anvil's first funded account.
        fn call_request(to: Address) -> TransactionRequest {
            TransactionRequest::default()
                .from(address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"))
                .to(to)
                .gas_limit(3_000_000)
        }

        /// 32-byte topic with the given last byte, as hex for a PUSH32 immediate.
        pub(super) fn topic_hex(last: u8) -> String {
            format!("{}{last:02x}", "00".repeat(31))
        }

        pub(super) fn hex_code(spaced_hex: &str) -> Bytes {
            Bytes::from(alloy::hex::decode(spaced_hex.replace(' ', "")).expect("valid hex"))
        }

        pub(super) fn addr_hex(a: Address) -> String {
            alloy::hex::encode(a.as_slice())
        }

        /// SSTORE(1,0x42); MSTORE(0,0xab); LOG1(mem[0..32], topic 0xaa);
        /// SSTORE(2,5); SSTORE(2,0) — net zero; SSTORE(5,0) — zeroes a pre-seeded slot; STOP.
        pub(super) fn eligible_code() -> Bytes {
            hex_code(&format!(
                "6042600155 60ab600052 7f{}60206000a1 6005600255 6000600255 6000600555 00",
                topic_hex(0xaa),
            ))
        }

        /// LOG1(topic 0xaa); DELEGATECALL(lib); POP; LOG1(topic 0xbb); STOP.
        /// True emission order with the lib's log is aa, cc, bb — a naive DFS
        /// over the call tree would give aa, bb, cc.
        pub(super) fn delegate_root_code(lib: Address) -> Bytes {
            hex_code(&format!(
                "7f{}60006000a1 6000600060006000 73{} 5af450 7f{}60006000a1 00",
                topic_hex(0xaa),
                addr_hex(lib),
                topic_hex(0xbb),
            ))
        }

        /// LOG1(topic 0xcc); SSTORE(3,7); STOP — runs in the root's storage context.
        pub(super) fn delegate_lib_code() -> Bytes {
            hex_code(&format!("7f{}60006000a1 6007600355 00", topic_hex(0xcc)))
        }

        /// CALL(callee, no args, no value); POP; SSTORE(4,1); STOP.
        pub(super) fn caller_code(callee: Address) -> Bytes {
            hex_code(&format!(
                "60006000600060006000 73{} 5af150 6001600455 00",
                addr_hex(callee),
            ))
        }

        /// SSTORE(1,9); STOP — the callee's own storage, reproduced only by CALL replay.
        pub(super) fn callee_code() -> Bytes {
            hex_code("6009600155 00")
        }

        /// SSTORE(1,0x42); LOG1(topic 0xdd, no data); REVERT(0,0).
        pub(super) fn reverter_code() -> Bytes {
            hex_code(&format!(
                "6042600155 7f{}60006000a1 60006000fd",
                topic_hex(0xdd)
            ))
        }

        /// DELEGATECALL(reverter); POP — swallow the failure; SSTORE(2,0x22); STOP.
        pub(super) fn catcher_code(lib: Address) -> Bytes {
            hex_code(&format!(
                "6000600060006000 73{} 5af450 6022600255 00",
                addr_hex(lib),
            ))
        }

        fn store_up(slot: u8, value: u8) -> StateUpdate {
            StateUpdate::Store(IStateUpdateTypes::Store {
                slot: B256::with_last_byte(slot),
                value: B256::with_last_byte(value),
            })
        }

        fn log1_up(topic: u8, data: Bytes) -> StateUpdate {
            StateUpdate::Log1(IStateUpdateTypes::Log1 {
                data,
                topic1: B256::with_last_byte(topic),
            })
        }

        /// Compare update lists by their ABI encoding — the equality that matters,
        /// since the encoded bytes are what ships to `verifyAndUpdate`.
        fn assert_updates_eq(actual: &[StateUpdate], expected: &[StateUpdate], ctx: &str) {
            assert_eq!(
                encode_state_updates_to_abi(actual),
                encode_state_updates_to_abi(expected),
                "{ctx}:\n  actual:   {actual:?}\n  expected: {expected:?}"
            );
        }

        /// Classify a call the way `try_prestate_net` does, using the real tracers.
        async fn classify_call(
            provider: &RootProvider<Ethereum>,
            to: Address,
        ) -> PrestateEligibility {
            let (diff, frame) = tokio::try_join!(
                get_prestate_diff_from_call(provider, call_request(to), BlockId::latest()),
                get_call_frame_from_call(provider, call_request(to), BlockId::latest()),
            )
            .expect("prestate/callTracer debug_traceCall failed");
            classify_prestate_eligibility(&frame, &diff, to)
        }

        /// Spawn an anvil that presents itself as Sepolia.
        ///
        /// The full encode path builds a revm executor, and
        /// [`chain_id_to_genesis_and_spec`] only knows mainnet, Sepolia, and Gnosis — anvil's
        /// default 31337 has no genesis or hardfork schedule to anchor a `SpecId` against.
        /// Tests that stop at extraction do not need this; ones that go through the estimate do.
        ///
        /// Like every [`LocalAnvil`], it runs Osaka, the fork the estimator prices Sepolia under
        /// (see `runs_unsupported_hardfork`). The pin matters most here: with chain id 11155111,
        /// anvil's default follows Sepolia's schedule, which from foundry 1.9 includes Amsterdam.
        /// Its state-creation repricing makes the node charge several times the replay's gas for
        /// new slots, so a call that fits its gas limit under Osaka runs out of gas on the node.
        async fn spawn_as_sepolia() -> LocalAnvil {
            spawn_as_sepolia_with(&[]).await
        }

        /// [`spawn_as_sepolia`] with extra anvil flags.
        async fn spawn_as_sepolia_with(extra_args: &[&str]) -> LocalAnvil {
            let chain_id = SEPOLIA_CHAIN_ID.to_string();
            let mut args = vec!["--chain-id", chain_id.as_str()];
            args.extend_from_slice(extra_args);
            LocalAnvil::spawn_with(&args).await
        }

        /// Run the full profiled entry point against anvil, so the assembled phase timings are
        /// the ones a caller actually receives.
        async fn encode_under(
            anvil: &LocalAnvil,
            cache: &EvmSketchExecutorCache,
            to: Address,
            block_number: u64,
            encoding: StateEncoding,
        ) -> EncodedStateUpdates {
            call_to_encoded_state_updates_with_evmsketch_profiled(
                cache,
                &anvil.url,
                call_request(to),
                block_number,
                encoding,
                SimProfile::Chain,
            )
            .await
            .expect("encode failed")
        }

        /// A consumer that takes ETH in and checks, at settlement, that it arrived — the shape of
        /// a deposit into a pool that must stay backed.
        ///
        /// With no calldata: `SSTORE(0, CALLVALUE)`, then `CALL(self, value 0, data 0x01000000)`,
        /// reverting if that call fails. With calldata (the self-call): revert unless
        /// `SELFBALANCE >= SLOAD(0)`. The diff is `[Store(0, value), Call(self, 0, 0x01000000)]`,
        /// and the call re-runs the balance check when the payload is applied, so it only lands
        /// when the settlement carries the ETH. The self-call carries a whole selector: settlement
        /// refuses one with fewer than four bytes of calldata whatever the call policy.
        pub(super) fn backed_deposit_code() -> Bytes {
            hex_code(
                "36 601f 57 34 6000 55 6001 6000 53 6000 6000 6004 6000 6000 30 5a f1 15 6029 57 00 \
                 5b 6000 54 47 10 6029 57 00 5b 6000 6000 fd",
            )
        }

        /// Returns one word, 0x2a.
        fn returner_code() -> Bytes {
            hex_code("602a 6000 52 6020 6000 f3")
        }

        /// Reverts with one word, 0x2a.
        fn data_reverter_code() -> Bytes {
            hex_code("602a 6000 52 6020 6000 fd")
        }

        /// A consumer that observes the world every way a v0.2.0 program pins, using some
        /// observations and dropping others:
        ///
        /// - a CALL with all gas, its result dropped;
        /// - a CALL capped at 2,300, its RETURNDATASIZE stored to slot 9;
        /// - a caught revert with data, dropped (a caught failure is pinned anyway);
        /// - a STATICCALL of the returner, its success stored to slot 6: the returner reads no
        ///   state, so the read is pinned by its code hash rather than run again (the same hash
        ///   `EXTCODESIZE` pins below, checked once);
        /// - BALANCE stored to slot 5, then the same BALANCE again to slot 8 (a repeat);
        /// - EXTCODESIZE stored to slot 7, SELFBALANCE dropped, then SSTORE(4, 1).
        fn observer_code(returner: Address, reverter: Address) -> Bytes {
            let r = addr_hex(returner);
            let v = addr_hex(reverter);
            hex_code(&format!(
                "6000 6000 6000 6000 6000 73{r} 5a f1 50 \
                 6000 6000 6000 6000 6000 73{r} 6108fc f1 50 3d 6009 55 \
                 6000 6000 6000 6000 6000 73{v} 5a f1 50 \
                 6000 6000 6000 6000 73{r} 5a fa 6006 55 \
                 73{r} 31 6005 55 \
                 73{r} 31 6008 55 \
                 73{r} 3b 6007 55 \
                 47 50 \
                 6001 6004 55 00"
            ))
        }

        /// The observation tracer runs on the node the scan `opcode_observation` makes: a read at
        /// target depth or in a library the consumer delegates to counts, and one inside a
        /// contract it calls doesn't.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn the_observation_tracer_finds_target_depth_reads() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let reader = address!("0x0000000000000000000000000000000000002101");
            let library = address!("0x0000000000000000000000000000000000002102");
            let delegator = address!("0x0000000000000000000000000000000000002103");
            let caller = address!("0x0000000000000000000000000000000000002104");
            // BALANCE(ADDRESS); POP; STOP
            set_code(&provider, reader, hex_code("30 31 50 00")).await;
            // SELFBALANCE; POP; STOP
            set_code(&provider, library, hex_code("47 50 00")).await;
            let lib = addr_hex(library);
            set_code(
                &provider,
                delegator,
                hex_code(&format!("6000 6000 6000 6000 73{lib} 5a f4 50 00")),
            )
            .await;
            let r = addr_hex(reader);
            set_code(
                &provider,
                caller,
                hex_code(&format!("6000 6000 6000 6000 6000 73{r} 5a f1 50 00")),
            )
            .await;

            for (to, expected) in [
                (reader, Some("BALANCE")),
                (delegator, Some("SELFBALANCE")),
                (caller, None),
            ] {
                let found = get_observation_from_call_with_profile(
                    &provider,
                    call_request(to),
                    BlockId::latest(),
                    SimProfile::Chain,
                )
                .await
                .expect("the tracer runs");
                assert_eq!(
                    found.as_deref().and_then(|r| r.split(' ').next()),
                    expected,
                    "{to}: {found:?}"
                );
            }
        }

        /// The in-process scan answers as the node's tracer does on real traces: a read at
        /// target depth or in a delegated library counts, one inside a called contract doesn't,
        /// and a call that writes storage and logs replays without diverging.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn the_local_scan_agrees_with_the_node() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let reader = address!("0x0000000000000000000000000000000000002201");
            let library = address!("0x0000000000000000000000000000000000002202");
            let delegator = address!("0x0000000000000000000000000000000000002203");
            let caller = address!("0x0000000000000000000000000000000000002204");
            let writer = address!("0x0000000000000000000000000000000000002205");
            // BALANCE(ADDRESS); POP; STOP
            set_code(&provider, reader, hex_code("30 31 50 00")).await;
            // SELFBALANCE; POP; STOP
            set_code(&provider, library, hex_code("47 50 00")).await;
            let lib = addr_hex(library);
            set_code(
                &provider,
                delegator,
                hex_code(&format!("6000 6000 6000 6000 73{lib} 5a f4 50 00")),
            )
            .await;
            let r = addr_hex(reader);
            set_code(
                &provider,
                caller,
                hex_code(&format!("6000 6000 6000 6000 6000 73{r} 5a f1 50 00")),
            )
            .await;
            // SSTORE(1, 42); LOG1(0, 0, topic 7); STOP
            set_code(
                &provider,
                writer,
                hex_code("602a 6001 55 6007 6000 6000 a1 00"),
            )
            .await;
            // A fixed block: the local scan doesn't replay at a tag.
            let block = BlockId::number(provider.get_block_number().await.expect("block number"));

            for (to, expected) in [
                (reader, Some("BALANCE")),
                (delegator, Some("SELFBALANCE")),
                (caller, None),
                (writer, None),
            ] {
                let request = call_request(to);
                let (diff, frame) = tokio::try_join!(
                    get_prestate_diff_from_call_with_profile(
                        &provider,
                        request.clone(),
                        block,
                        SimProfile::Chain
                    ),
                    get_call_frame_from_call_with_profile(
                        &provider,
                        request.clone(),
                        block,
                        SimProfile::Chain
                    ),
                )
                .expect("the native tracers run");
                let local = local_observation(
                    &provider,
                    &MuxSupport::default(),
                    &diff,
                    &frame,
                    &request,
                    block,
                    SimProfile::Chain,
                )
                .await
                .expect("the replay matches the node's run");
                let node = get_observation_from_call_with_profile(
                    &provider,
                    request,
                    block,
                    SimProfile::Chain,
                )
                .await
                .expect("the tracer runs");
                assert_eq!(local, node, "{to}");
                assert_eq!(
                    local.as_deref().and_then(|r| r.split(' ').next()),
                    expected,
                    "{to}: {local:?}"
                );
            }
        }

        /// A real trace, encoded and priced by the settlement handler: every pin the walk
        /// records (call results, a caught revert, the cap, the read checks, a resolved code hash)
        /// holds when settlement re-checks it, under both struct-log encoders. Only what the
        /// consumer used is pinned, and the repeated read is checked once.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_pins_hold_against_the_handler() {
            use alloy::sol_types::{SolType, sol_data};

            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001010");
            let returner = address!("0x0000000000000000000000000000000000001011");
            let reverter = address!("0x0000000000000000000000000000000000001012");
            set_code(&provider, returner, returner_code()).await;
            set_code(&provider, reverter, data_reverter_code()).await;
            set_code(&provider, consumer, observer_code(returner, reverter)).await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);

            for encoding in [StateEncoding::Legacy, StateEncoding::Canonical] {
                let encoded = call_to_encoded_state_updates_with_evmsketch_profiled(
                    &cache,
                    &anvil.url,
                    call_request(consumer),
                    block,
                    encoding,
                    SimProfile::Chain,
                )
                .await
                .unwrap_or_else(|e| panic!("{encoding:?}: every pin must hold: {e:#}"));
                assert!(!encoded.is_heuristic, "{encoding:?}: priced by execution");

                type Program = (
                    sol_data::Array<sol_data::Uint<8>>,
                    sol_data::Array<sol_data::Bytes>,
                );
                type CallOp = (
                    sol_data::Address,
                    sol_data::Uint<256>,
                    sol_data::Bytes,
                    sol_data::FixedBytes<32>,
                    sol_data::Uint<256>,
                );
                let (types, args) =
                    Program::abi_decode_params(&encoded.storage_updates).expect("a program");
                let count = |kind: u8| types.iter().filter(|t| **t == kind).count();
                assert_eq!(count(1), 3, "{encoding:?}: three CALLs: {types:?}");
                assert_eq!(
                    count(10),
                    0,
                    "{encoding:?}: no STATICCALL_CHECK of stateless code"
                );
                assert_eq!(
                    count(11),
                    1,
                    "{encoding:?}: one BALANCE_CHECK, no SELFBALANCE"
                );
                assert_eq!(
                    count(12),
                    1,
                    "{encoding:?}: the stateless read and EXTCODESIZE pin the returner's code \
                     hash, once"
                );
                let pinned: Vec<bool> = types
                    .iter()
                    .zip(&args)
                    .filter(|(kind, _)| **kind == 1)
                    .map(|(_, op)| {
                        let (_, _, _, hash, _) = CallOp::abi_decode_params(op).expect("a CALL op");
                        !hash.is_zero()
                    })
                    .collect();
                assert_eq!(
                    pinned,
                    [false, true, true],
                    "{encoding:?}: the dropped result goes unpinned"
                );
            }
        }

        /// A consumer that stores a word of another contract's code: the walk pins that code
        /// where the copy happened, the pin holds on the state the trace ran on, and settlement
        /// fails it with `ObservationMismatch` once the code changes (#269).
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn a_code_copy_pin_fails_once_the_code_changes() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001013");
            let data = address!("0x0000000000000000000000000000000000001014");
            let mine = || async {
                let _: serde_json::Value = provider
                    .raw_request("evm_mine".into(), ())
                    .await
                    .expect("evm_mine");
            };
            let code = hex_code("aabbccdd 00112233");
            set_code(&provider, data, code.clone()).await;
            // EXTCODECOPY(data, 0, 0, 32); SSTORE(1, MLOAD(0)); STOP
            set_code(
                &provider,
                consumer,
                hex_code(&format!(
                    "6020 6000 6000 73{} 3c 6000 51 6001 55 00",
                    addr_hex(data)
                )),
            )
            .await;
            mine().await;
            let block = provider.get_block_number().await.expect("block number");

            let trace = get_trace_from_call(&provider, call_request(consumer), block.into())
                .await
                .expect("trace");
            let (mut updates, _, _) =
                gas_analyzer_core::compute_state_updates_canonical(trace, consumer)
                    .expect("canonical walk");
            gas_analyzer_rpc::resolve_code_hashes(&provider, block.into(), &mut updates)
                .await
                .expect("the copied code resolves");
            assert!(
                matches!(updates.as_slice(), [StateUpdate::CodehashCheck(c), StateUpdate::Store(_)]
                    if c.account == data && c.codehash == alloy::primitives::keccak256(&code)),
                "{updates:?}"
            );

            let caller = call_request(consumer).from.expect("a caller");
            let cache = EvmSketchExecutorCache::new(4);
            let estimate = |block: u64| {
                let (cache, updates, url) = (&cache, &updates, &anvil.url);
                async move {
                    cache
                        .get_or_build(url, block)
                        .await
                        .expect("executor")
                        .estimate_state_changes_gas_with_hints_timed(
                            consumer,
                            caller,
                            updates,
                            &HashMap::new(),
                            U256::ZERO,
                        )
                        .await
                }
            };
            estimate(block)
                .await
                .expect("the pin holds where the trace ran");

            set_code(&provider, data, hex_code("aabbccdd 00112234")).await;
            mine().await;
            let moved = provider.get_block_number().await.expect("block number");
            let err = estimate(moved).await.expect_err("the code moved");
            let mismatch = gas_analyzer_estimator::observation_mismatch(&err)
                .unwrap_or_else(|| panic!("an ObservationMismatch: {err:#}"));
            assert_eq!(mismatch.index, U256::ZERO);
            assert_eq!(mismatch.expected, alloy::primitives::keccak256(&code));
        }

        /// The gas estimate must replay the payload with the call's `msg.value`. A consumer that
        /// checks the ETH a call brought in (a deposit that must stay backed) otherwise reverts in
        /// the estimate — an analysis failure for a call that settles fine when sent with its value.
        // `SimpleRpcDb` reads uncached state through `block_in_place`, which panics on a
        // current-thread runtime.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_estimate_replays_with_the_calls_value() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001007");
            set_code(&provider, consumer, backed_deposit_code()).await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);
            let value = U256::from(10u64).pow(U256::from(16u64)); // 0.01 ETH

            let encoded = call_to_encoded_state_updates_with_evmsketch_profiled(
                &cache,
                &anvil.url,
                call_request(consumer).value(value),
                block,
                StateEncoding::Legacy,
                SimProfile::Chain,
            )
            .await
            .expect(
                "a deposit that brings its ETH must analyze and price, not revert in the estimate",
            );

            assert_eq!(
                encoded.update_count, 2,
                "Store(0, value) and the backing self-call"
            );
            assert!(encoded.gas_estimate > 0, "the payload is priced");
        }

        /// The flat path commits the inputs it traced exactly as a frame tree does: the caller,
        /// calldata, value, anchor hash and resolved gas, and refuses what it can't commit.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_flat_encode_commits_its_traced_inputs() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001007");
            set_code(&provider, consumer, backed_deposit_code()).await;
            let block = provider.get_block_number().await.expect("block number");
            let anchor = provider
                .get_block_by_number(BlockNumberOrTag::Number(block))
                .await
                .expect("anchor block")
                .expect("anchor block exists")
                .header;
            let cache = EvmSketchExecutorCache::new(4);
            let value = U256::from(10u64).pow(U256::from(16u64)); // 0.01 ETH
            let encode = |request: TransactionRequest| {
                call_to_encoded_state_updates_with_evmsketch_profiled(
                    &cache,
                    &anvil.url,
                    request,
                    block,
                    StateEncoding::Legacy,
                    SimProfile::Chain,
                )
            };

            let gassed = encode(call_request(consumer).value(value))
                .await
                .expect("encode");
            let inputs = &gassed.inputs;
            assert_eq!(
                inputs.caller,
                address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266")
            );
            assert_eq!(inputs.calldata, Bytes::new());
            assert_eq!(inputs.calldata_hash(), keccak256([]));
            assert_eq!(inputs.chain_id, SEPOLIA_CHAIN_ID);
            assert_eq!(inputs.selector, FixedBytes::ZERO);
            assert_eq!(inputs.value, value);
            assert_eq!(inputs.anchor_block_number, block);
            assert_eq!(inputs.anchor_block_hash, anchor.hash);
            assert_eq!(inputs.gas_limit, 3_000_000);
            assert_eq!(inputs.block_gas_limit, 0);
            assert_eq!(
                gassed.inputs_hash(),
                gas_analyzer_core::nested::inputs_hash(
                    inputs.caller,
                    block,
                    anchor.hash,
                    keccak256([]),
                    3_000_000,
                    0,
                    B256::ZERO,
                )
            );

            // No request gas: the most one transaction may use at the anchor, never the node's
            // own default.
            let mut ungassed = call_request(consumer).value(value);
            ungassed.gas = None;
            let ungassed = encode(ungassed).await.expect("encode");
            assert_eq!(ungassed.inputs.gas_limit, anchor.gas_limit.min(1 << 24));

            // Over EIP-7825's cap (Sepolia is past Osaka): refused.
            let over = call_request(consumer).value(value).gas_limit((1 << 24) + 1);
            let Err(err) = encode(over).await else {
                panic!("over-cap request gas is refused");
            };
            assert!(err.to_string().contains("one transaction may use"), "{err}");

            // No sender: refused, since the commitment binds it.
            let mut anonymous = call_request(consumer).value(value);
            anonymous.from = None;
            let Err(err) = encode(anonymous).await else {
                panic!("a request without 'from' is refused");
            };
            assert!(err.to_string().contains("must set 'from'"), "{err}");
        }

        /// As [`test_estimate_replays_with_the_calls_value`], through the frame-tree entry point.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_frame_tree_estimate_replays_with_the_calls_value() {
            let anvil = spawn_as_sepolia().await;
            let consumer = address!("0x0000000000000000000000000000000000001007");
            set_code(&anvil.provider(), consumer, backed_deposit_code()).await;
            let value = U256::from(10u64).pow(U256::from(16u64)); // 0.01 ETH

            let tree = frame_tree(&anvil, call_request(consumer).value(value), &FREE_NESTING).await;

            assert_eq!(tree.frames.len(), 1);
            assert!(tree.gas_estimate > 0, "the payload is priced");
        }

        /// The struct-log path must attribute cost to both a fetch and a parse. This is the
        /// distinction the whole split exists for: a slow task here is slow because of a remote
        /// trace or because of local parsing, and the two have different fixes.
        // `SimpleRpcDb` reads uncached state through `block_in_place`, which panics on a
        // current-thread runtime.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_struct_log_path_attributes_both_fetch_and_parse() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            // A hundred-slot writer, so the parse cost is decisively non-zero rather than
            // riding on clock granularity, while the call still fits the request's gas.
            set_code(&provider, consumer, hundred_slot_writer_code()).await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);

            let encoded =
                encode_under(&anvil, &cache, consumer, block, StateEncoding::Legacy).await;

            assert_eq!(encoded.extraction, Extraction::StructLog);
            assert!(
                encoded.timings.trace_fetch > Duration::ZERO,
                "struct-log extraction fetches a trace"
            );
            assert!(
                encoded.timings.parse > Duration::ZERO,
                "struct-log extraction parses every log"
            );
            assert!(
                encoded.timings.revm_estimate > Duration::ZERO,
                "the payload is priced under revm"
            );
        }

        /// The net form must report exactly zero parse cost, because it never fetches a
        /// struct-log trace at all. This is what makes the `prestate-net` saving directly
        /// measurable rather than inferred.
        // `SimpleRpcDb` reads uncached state through `block_in_place`, which panics on a
        // current-thread runtime.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_the_net_form_never_pays_a_struct_log_parse() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, consumer, eligible_code()).await;
            set_storage(
                &provider,
                consumer,
                B256::with_last_byte(5),
                B256::with_last_byte(0x99),
            )
            .await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);

            let encoded =
                encode_under(&anvil, &cache, consumer, block, StateEncoding::PrestateNet).await;

            assert_eq!(encoded.extraction, Extraction::PrestateNet);
            assert_eq!(
                encoded.timings.parse,
                Duration::ZERO,
                "the net form returns before the struct-log parse"
            );
            assert!(
                encoded.timings.trace_fetch > Duration::ZERO,
                "the net form still reads two tracers"
            );
        }

        /// A call with no net form pays for the prestate tracers *and* the struct-log path. The
        /// timings must show both, or `prestate-net` would look free on exactly the workloads
        /// where it is most expensive.
        // `SimpleRpcDb` reads uncached state through `block_in_place`, which panics on a
        // current-thread runtime.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_a_prestate_fallback_reports_paying_for_both_paths() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let callee = address!("0x0000000000000000000000000000000000002002");
            let caller = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, callee, callee_code()).await;
            set_code(&provider, caller, caller_code(callee)).await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);

            // An external CALL is not representable in the net form, so the dispatcher falls back.
            assert!(matches!(
                classify_call(&provider, caller).await,
                PrestateEligibility::Fallback(_)
            ));

            let encoded =
                encode_under(&anvil, &cache, caller, block, StateEncoding::PrestateNet).await;

            assert_eq!(encoded.extraction, Extraction::PrestateFallback);
            assert!(
                encoded.timings.parse > Duration::ZERO,
                "the fallback ran the struct-log extractor"
            );
            assert!(
                encoded.timings.trace_fetch > Duration::ZERO,
                "trace_fetch covers the wasted prestate tracers plus the struct-log trace"
            );
        }

        /// The executor cache hit must be reported, because it is worth tens of milliseconds of
        /// `executor_build` and without it the build histogram cannot be read.
        // `SimpleRpcDb` reads uncached state through `block_in_place`, which panics on a
        // current-thread runtime.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_executor_cache_hit_is_reported() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, consumer, eligible_code()).await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);

            let first = encode_under(&anvil, &cache, consumer, block, StateEncoding::Legacy).await;
            assert!(
                !first.executor_cache_hit,
                "a cold cache must build the executor"
            );

            // Same (rpc_url, block) key, so the second run reuses the executor.
            let second = encode_under(&anvil, &cache, consumer, block, StateEncoding::Legacy).await;
            assert!(second.executor_cache_hit, "the second run hits the cache");
            assert!(
                second.timings.executor_build < first.timings.executor_build,
                "a hit must be cheaper than the build it avoided: hit {:?} vs miss {:?}",
                second.timings.executor_build,
                first.timings.executor_build
            );
        }

        /// `SSTORE(0, 1)`, then `REVERT`: a write the EVM rolls back, which the struct log still
        /// records.
        fn write_then_revert_code() -> Bytes {
            hex_code("6001600055 60006000fd")
        }

        /// A call that reverts after writing has no program under any encoding or entry point.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_a_reverted_call_is_an_evm_failure() {
            let anvil = spawn_as_sepolia().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, consumer, write_then_revert_code()).await;
            let block = provider.get_block_number().await.expect("block number");
            let cache = EvmSketchExecutorCache::new(4);
            let anchor_hash = provider
                .get_block_by_number(block.into())
                .await
                .expect("anchor block")
                .expect("anchor block exists")
                .header
                .hash;
            // Typed as an EVM failure, and carrying the anchor it was observed at.
            let is_evm_failure = |error: &anyhow::Error| {
                error.downcast_ref::<EvmFailure>().is_some()
                    && failed_trace_inputs(error).is_some_and(|inputs| {
                        inputs.anchor_block_number == block
                            && inputs.anchor_block_hash == anchor_hash
                            && inputs.gas_limit > 0
                    })
            };

            for encoding in [
                StateEncoding::Legacy,
                StateEncoding::Canonical,
                StateEncoding::PrestateNet,
            ] {
                let error = call_to_encoded_state_updates_with_evmsketch_profiled(
                    &cache,
                    &anvil.url,
                    call_request(consumer),
                    block,
                    encoding,
                    SimProfile::Chain,
                )
                .await
                .expect_err("a reverted call has no program");
                assert!(is_evm_failure(&error), "{encoding:?}: {error:#}");
            }

            for encoding in [StateEncoding::Canonical, StateEncoding::PrestateNet] {
                let error = call_to_frame_tree_with_evmsketch(
                    &cache,
                    &anvil.url,
                    call_request(consumer),
                    block,
                    encoding,
                    SimProfile::Chain,
                    &gas_analyzer_core::nested::NESTING_COST_MODEL_V1,
                )
                .await
                .expect_err("a reverted call has no frame tree");
                assert!(is_evm_failure(&error), "{encoding:?}: {error:#}");
            }
        }

        /// Extract the same call under an encoding, through the real dispatcher, on the real chain
        /// environment.
        async fn extract_under(
            provider: &RootProvider<Ethereum>,
            to: Address,
            encoding: StateEncoding,
        ) -> (Vec<StateUpdate>, HashSet<Opcode>) {
            let extracted = extract_state_updates_hybrid(
                provider,
                &MuxSupport::default(),
                call_request(to),
                BlockId::latest(),
                to,
                encoding,
                SimProfile::Chain,
            )
            .await
            .expect("extraction failed");
            (extracted.state_updates, extracted.skipped_opcodes)
        }

        /// Extract under a simulation profile, holding the encoding at `PrestateNet`.
        async fn extract_under_profile(
            provider: &RootProvider<Ethereum>,
            to: Address,
            profile: SimProfile,
        ) -> (Vec<StateUpdate>, HashSet<Opcode>) {
            let extracted = extract_state_updates_hybrid(
                provider,
                &MuxSupport::default(),
                call_request(to),
                BlockId::latest(),
                to,
                StateEncoding::PrestateNet,
                profile,
            )
            .await
            .expect("extraction failed");
            (extracted.state_updates, extracted.skipped_opcodes)
        }

        /// The error a `PrestateNet` extraction under `profile` fails with.
        async fn extract_error_under_profile(
            provider: &RootProvider<Ethereum>,
            to: Address,
            profile: SimProfile,
        ) -> anyhow::Error {
            match extract_state_updates_hybrid(
                provider,
                &MuxSupport::default(),
                call_request(to),
                BlockId::latest(),
                to,
                StateEncoding::PrestateNet,
                profile,
            )
            .await
            {
                Ok(extracted) => panic!("extracted {:?}", extracted.state_updates),
                Err(error) => error,
            }
        }

        /// Run the `PrestateNet` dispatcher and, for comparison, each struct-log encoder directly.
        ///
        /// `PrestateNet` falls back to the *canonical* encoder for calls with no net form, so that — not
        /// legacy — is what a fallback result must equal. Legacy is returned too because several tests
        /// contrast the three representations.
        async fn extract_all(
            provider: &RootProvider<Ethereum>,
            to: Address,
        ) -> (Vec<StateUpdate>, Vec<StateUpdate>, Vec<StateUpdate>) {
            let (net, _) = extract_under(provider, to, StateEncoding::PrestateNet).await;
            let trace = get_trace_from_call(provider, call_request(to), BlockId::latest())
                .await
                .expect("struct-log debug_traceCall failed");
            let legacy = gas_analyzer_core::compute_state_updates(trace.clone(), None)
                .expect("compute_state_updates failed")
                .state_updates;
            let (canonical, _, _) = gas_analyzer_core::compute_state_updates_canonical(trace, to)
                .expect("canonical extraction failed");
            (net, legacy, canonical)
        }

        /// anvil has no `muxTracer`, so the one-call request reports it unsupported rather than
        /// failing, and the net form is built from the two tracers requested separately.
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_endpoint_without_mux_tracer_falls_back_to_separate_tracers() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, consumer, eligible_code()).await;

            let muxed = get_prestate_diff_and_call_frame_with_profile(
                &provider,
                call_request(consumer),
                BlockId::latest(),
                SimProfile::Chain,
            )
            .await
            .expect("an unsupported tracer is not an error");
            assert!(
                matches!(muxed, MuxedTraces::Unsupported),
                "anvil reports muxTracer unsupported: {muxed:?}"
            );

            let (diff, frame) = prestate_diff_and_call_frame(
                &provider,
                &MuxSupport::default(),
                &call_request(consumer),
                BlockId::latest(),
                SimProfile::Chain,
            )
            .await
            .expect("separate tracers succeed");
            assert_eq!(
                (diff, frame),
                tokio::try_join!(
                    get_prestate_diff_from_call(
                        &provider,
                        call_request(consumer),
                        BlockId::latest()
                    ),
                    get_call_frame_from_call(&provider, call_request(consumer), BlockId::latest()),
                )
                .unwrap()
            );
        }

        /// Eligible call, against a real tracer: the net form reaches the same end state and event
        /// stream as the struct-log encoders while committing to different bytes — the write-then-restore
        /// of slot 2 disappears, intermediate values collapse, stores are slot-sorted ahead of logs.
        /// Pinning both outputs is what keeps that difference deliberate rather than incidental.
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_net_form_differs_from_struct_log_on_eligible_call() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, consumer, eligible_code()).await;
            // Pre-seed slot 5 so the contract's SSTORE(5,0) is a real zeroing write.
            set_storage(
                &provider,
                consumer,
                B256::with_last_byte(5),
                B256::with_last_byte(0x99),
            )
            .await;

            assert!(
                matches!(
                    classify_call(&provider, consumer).await,
                    PrestateEligibility::Eligible
                ),
                "self-contained SSTORE+LOG call must be prestate-eligible"
            );

            let (_, skipped) = extract_under(&provider, consumer, StateEncoding::PrestateNet).await;
            assert!(skipped.is_empty(), "net form reports no skipped opcodes");

            let (net, legacy, _) = extract_all(&provider, consumer).await;
            let word_ab = Bytes::copy_from_slice(B256::with_last_byte(0xab).as_slice());
            assert_updates_eq(
                &net,
                &[
                    store_up(1, 0x42),
                    store_up(5, 0),
                    log1_up(0xaa, word_ab.clone()),
                ],
                "net form: net stores (slot-sorted, net-zero slot 2 omitted, zeroing kept), then logs",
            );
            assert_updates_eq(
                &legacy,
                &[
                    store_up(1, 0x42),
                    log1_up(0xaa, word_ab),
                    store_up(2, 5),
                    store_up(2, 0),
                    store_up(5, 0),
                ],
                "legacy: every write in execution order",
            );
        }

        /// Logs emitted around a DELEGATECALL must come out in true emission order
        /// (root log, lib log, root log) on BOTH paths — this is the `position`/
        /// `index` interleaving working against a real tracer, and the delegatecall
        /// SSTORE must land on the root's storage.
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_delegatecall_log_ordering_matches_between_paths() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let root = address!("0x0000000000000000000000000000000000001002");
            let lib = address!("0x0000000000000000000000000000000000001003");
            set_code(&provider, root, delegate_root_code(lib)).await;
            set_code(&provider, lib, delegate_lib_code()).await;

            assert!(
                matches!(
                    classify_call(&provider, root).await,
                    PrestateEligibility::Eligible
                ),
                "delegatecall-only call must be prestate-eligible"
            );

            let (net, legacy, _) = extract_all(&provider, root).await;
            assert_updates_eq(
                &net,
                &[
                    store_up(3, 7),
                    log1_up(0xaa, Bytes::new()),
                    log1_up(0xcc, Bytes::new()),
                    log1_up(0xbb, Bytes::new()),
                ],
                "net form: delegatecall store on root, logs interleaved aa, cc, bb",
            );

            // Event order is the one thing every encoding must agree on — it is observable on chain via
            // the receipt, unlike the storage-write layout. This is the check that validates the
            // `position`/`index` reconstruction against a real tracer rather than a synthetic frame.
            let logs_only = |updates: &[StateUpdate]| -> Vec<String> {
                updates
                    .iter()
                    .filter(|u| matches!(u, StateUpdate::Log1(_)))
                    .map(|u| format!("{u:?}"))
                    .collect()
            };
            assert_eq!(
                logs_only(&net),
                logs_only(&legacy),
                "event order must match the struct-log encoder's true emission order"
            );
        }

        /// A regular CALL at target depth is not representable by a net diff: the dispatcher must fall
        /// back and return exactly what `PrestateNet`'s struct-log encoder — the *canonical* one —
        /// returns (a replayable CALL op + the consumer's own store; the callee's internals excluded).
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_hybrid_falls_back_on_regular_call() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let caller = address!("0x0000000000000000000000000000000000001004");
            let callee = address!("0x0000000000000000000000000000000000001005");
            set_code(&provider, caller, caller_code(callee)).await;
            set_code(&provider, callee, callee_code()).await;

            assert!(
                matches!(
                    classify_call(&provider, caller).await,
                    PrestateEligibility::Fallback(_)
                ),
                "regular CALL must force the struct-log fallback"
            );

            let (net, _, canonical) = extract_all(&provider, caller).await;
            assert_updates_eq(
                &net,
                &canonical,
                "on fallback, PrestateNet must equal its paired canonical encoder",
            );
            assert_updates_eq(
                &net,
                &[
                    StateUpdate::Call(IStateUpdateTypes::Call {
                        target: callee,
                        value: U256::ZERO,
                        callargs: Bytes::new(),
                        // The caller drops the result, so the call only has to succeed.
                        resultHash: alloy::primitives::B256::ZERO,
                        gasLimit: alloy::primitives::U256::MAX,
                    }),
                    store_up(4, 1),
                ],
                "fallback output: CALL op (callee internals excluded) then own store",
            );
        }

        /// A reverted call is never eligible, and `PrestateNet` rejects it. Without the classifier's
        /// failure check the net form would classify this Eligible and emit the LOG the tracer still
        /// reports for the reverted root frame — anvil does not prune it, though geth does — on top of
        /// an empty storage diff, i.e. an event that never happened.
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_prestate_net_rejects_reverted_call() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let reverter = address!("0x0000000000000000000000000000000000001006");
            set_code(&provider, reverter, reverter_code()).await;

            assert!(
                matches!(
                    classify_call(&provider, reverter).await,
                    PrestateEligibility::Fallback(_)
                ),
                "reverted call must force the struct-log fallback"
            );

            let error = extract_error_under_profile(&provider, reverter, SimProfile::Chain).await;
            assert!(
                error.downcast_ref::<EvmFailure>().is_some(),
                "a reverted call is an EVM failure, not a program: {error:#}"
            );
        }

        /// A DELEGATECALL child that reverts while its parent succeeds: the child's
        /// ops rolled back (absent from the net diff) but the struct-log path still
        /// extracts them at target depth. This is the sharpest difference between the three encodings,
        /// and the case where `Legacy` is outright wrong.
        ///
        /// The catcher DELEGATECALLs a library that stores slot 1 and emits a log before reverting,
        /// discards the failure flag, then stores slot 2 and returns successfully. Because DELEGATECALL
        /// runs in the catcher's storage context, the rolled-back write targeted the catcher's own slot 1
        /// — so only the slot-2 write survives on chain, and no event is emitted at all.
        ///
        /// `Legacy` nonetheless emits the rolled-back store *and* the rolled-back log. Applying that
        /// program through `verifyAndUpdate` would write slot 1 and emit an event that never happened —
        /// the silent-corruption hazard `Legacy`'s own docs warn about, reproduced here against a real
        /// node. It is pinned rather than fixed because `Legacy` is frozen: changing it would change the
        /// digest of every deployment still signing it. See gas-analyzer#178.
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_caught_reverted_delegatecall_is_dropped_by_net_form_but_kept_by_legacy() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let catcher = address!("0x0000000000000000000000000000000000001007");
            let reverter = address!("0x0000000000000000000000000000000000001006");
            set_code(&provider, catcher, catcher_code(reverter)).await;
            set_code(&provider, reverter, reverter_code()).await;

            // The parent frame succeeded, so the call keeps its net form: a reverted child's effects are
            // absent from the net diff by construction, and its logs are excluded when collecting.
            assert!(
                matches!(
                    classify_call(&provider, catcher).await,
                    PrestateEligibility::Eligible
                ),
                "a caught revert inside a transparent frame does not cost the call its net form"
            );

            let (net, legacy, canonical) = extract_all(&provider, catcher).await;
            assert_updates_eq(
                &net,
                &[store_up(2, 0x22)],
                "net form: only the write that survived the revert, and no event",
            );
            assert_updates_eq(
                &canonical,
                &[store_up(2, 0x22)],
                "canonical journals per frame and discards the reverted child, agreeing on the effect",
            );
            assert_updates_eq(
                &legacy,
                &[
                    store_up(1, 0x42),
                    log1_up(0xdd, Bytes::new()),
                    store_up(2, 0x22),
                ],
                "legacy replays the rolled-back store and log — a known unsoundness, pinned so a change \
             to it is a deliberate digest migration rather than an accident",
            );
        }

        /// Shape contract of the two new rpc helpers against a real node: the
        /// prestate diff carries the consumer's changed slots, and the call frame
        /// carries logs with `position` populated.
        #[tokio::test]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_prestate_rpc_helpers_return_diff_and_frame() {
            let anvil = LocalAnvil::spawn().await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000001001");
            set_code(&provider, consumer, eligible_code()).await;

            let diff =
                get_prestate_diff_from_call(&provider, call_request(consumer), BlockId::latest())
                    .await
                    .expect("prestate tracer");
            let post_storage = &diff
                .post
                .get(&consumer)
                .expect("consumer must appear in post state")
                .storage;
            assert_eq!(
                post_storage.get(&B256::with_last_byte(1)),
                Some(&B256::with_last_byte(0x42)),
                "diff must carry the consumer's changed slot"
            );

            let frame =
                get_call_frame_from_call(&provider, call_request(consumer), BlockId::latest())
                    .await
                    .expect("call tracer");
            assert_eq!(
                frame.logs.len(),
                1,
                "callTracer must return the emitted log"
            );
            assert!(
                frame.logs[0].position.is_some(),
                "log position must be populated — ordered_target_depth_logs depends on it"
            );
            assert_eq!(
                frame.logs[0].topics.as_deref(),
                Some(&[B256::with_last_byte(0xaa)][..]),
                "log topic must round-trip"
            );
        }

        // ========================================================================
        // Unbounded profile (SimProfile::Unbounded) — anvil integration tests
        //
        // These spawn anvil with `--disable-block-gas-limit` (the node-side
        // requirement the profile documents) and prove the mode's two halves:
        // compute beyond any real block extracts fine, and the extracted payload
        // must still fit in one on-chain transaction.
        // ========================================================================

        /// ~40M-gas busy loop (1,000,000 iterations × ~40 gas), then exactly one
        /// SSTORE(1, 0x42) and one LOG1(topic 0xee) — a minimal payload with
        /// compute far beyond a 30M block.
        ///
        /// Layout: PUSH3 1_000_000; loop{ DUP1 ISZERO PUSH1 end JUMPI; PUSH1 1
        /// SWAP1 SUB; PUSH1 4 JUMP }; end: POP; SSTORE; LOG1; STOP.
        fn gigagas_burner_code() -> Bytes {
            hex_code(&format!(
                "620f4240 5b 80 15 6011 57 6001 90 03 6004 56 5b 50 6042600155 7f{}60006000a1 00",
                topic_hex(0xee),
            ))
        }

        /// `SSTORE(1, 0x42)` and then the same busy loop, so the write lands before the gas runs
        /// out. Jump targets are shifted by the 5 bytes of the leading store.
        fn write_then_gigagas_code() -> Bytes {
            hex_code("6042600155 620f4240 5b 80 15 6016 57 6001 90 03 6009 56 5b 50 00")
        }

        /// Writes slots 1,000 down to 1, one `SSTORE` each — a diff far too large to apply in a
        /// single transaction, used to exercise the payload budget.
        ///
        /// Layout: PUSH2 1000; loop{ DUP1 ISZERO PUSH1 end JUMPI; DUP1 PUSH1 1 SWAP1 SSTORE;
        /// PUSH1 1 SWAP1 SUB; PUSH1 3 JUMP }; end: STOP.
        fn thousand_slot_writer_code() -> Bytes {
            hex_code("6103e8 5b 80 15 6015 57 80 6001 90 55 6001 90 03 6003 56 5b 00")
        }

        /// The same loop over slots 100 down to 1, about 2.2M gas.
        fn hundred_slot_writer_code() -> Bytes {
            hex_code("6064 5b 80 15 6014 57 80 6001 90 55 6001 90 03 6002 56 5b 00")
        }

        /// Same busy loop, but writing TWO slots — a consumer that is not
        /// single-slot-commitment-shaped, which the payload budget now permits.
        fn gigagas_two_slot_code() -> Bytes {
            hex_code("620f4240 5b 80 15 6011 57 6001 90 03 6004 56 5b 50 6042600155 6043600255 00")
        }

        /// The consequence of running `Unbounded` against a node whose execution cap was never
        /// lifted, pinned so it cannot drift.
        ///
        /// The consumer writes one slot and then runs out of gas. The struct log still records the
        /// write, so without the failure check a clamped node would sign an intermediate state the
        /// real execution never ended at. It fails instead, and the clamped operator declines
        /// rather than voting for a partial write.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn chain_profile_oog_after_a_write_is_an_evm_failure() {
            let anvil = LocalAnvil::spawn_with(&["--disable-block-gas-limit"]).await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000002003");
            set_code(&provider, consumer, write_then_gigagas_code()).await;

            let error = extract_error_under_profile(&provider, consumer, SimProfile::Chain).await;
            assert!(
                error.downcast_ref::<EvmFailure>().is_some(),
                "a clamped node fails the call rather than signing the pre-OOG write: {error:#}"
            );

            let (lifted, _) =
                extract_under_profile(&provider, consumer, SimProfile::Unbounded).await;
            assert_updates_eq(
                &lifted,
                &[store_up(1, 0x42)],
                "the cap-lifted run completes the loop and commits the slot",
            );
        }

        /// Under `Chain` the burner OOGs (tx gas 3M < 40M needed): the #165 revert
        /// classification forces fallback, which rejects the halted call. Under `Unbounded` the
        /// same call — same request, gas lifted to the pinned 2^40 override — extracts exactly
        /// [Store(1,0x42), Log1(0xee)] via the prestate fast path.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn test_unbounded_profile_extracts_beyond_block_gas_limit() {
            let anvil = LocalAnvil::spawn_with(&["--disable-block-gas-limit"]).await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000002001");
            set_code(&provider, consumer, gigagas_burner_code()).await;

            // Chain profile: the 3M tx gas from call_request stands, the loop
            // OOGs, and the reverted root frame must classify as Fallback.
            let chain_classification = classify_call(&provider, consumer).await;
            assert!(
                matches!(
                    &chain_classification,
                    PrestateEligibility::Fallback(reason) if reason.contains("reverted")
                ),
                "OOG under Chain profile must force the struct-log fallback, never an unsound diff; \
                 got {chain_classification:?}"
            );

            // A node whose execution cap has not been lifted behaves exactly like this: the call
            // OOGs, so the operator declines instead of signing a payload that disagrees with every
            // correctly-provisioned one.
            let error = extract_error_under_profile(&provider, consumer, SimProfile::Chain).await;
            assert!(
                error.downcast_ref::<EvmFailure>().is_some(),
                "a clamped node fails the call rather than signing for it: {error:#}"
            );

            // Unbounded: identical request; the profile's pinned tx-gas override
            // replaces the request's 3M and the burner completes.
            let extracted = extract_state_updates_hybrid(
                &provider,
                &MuxSupport::default(),
                call_request(consumer),
                BlockId::latest(),
                consumer,
                StateEncoding::PrestateNet,
                SimProfile::Unbounded,
            )
            .await
            .expect("unbounded extraction must succeed on a >30M-gas call");
            let (updates, skipped) = (extracted.state_updates, extracted.skipped_opcodes);
            assert!(skipped.is_empty(), "no opcodes should be skipped");
            assert_updates_eq(
                &updates,
                &[store_up(1, 0x42), log1_up(0xee, Bytes::new())],
                "40M gas of compute must reduce to one Store and one Log",
            );
            validate_unbounded_cost(
                &updates,
                0,
                SignatureType::Bls.turetzky_upper_gas_limit(),
                UNBOUNDED_PAYLOAD_GAS_BUDGET,
            )
            .expect("a one-store payload is far under the transaction budget");
        }

        /// A two-slot writer is **accepted**. The gate prices the payload instead of counting its
        /// writes, so a consumer that is not single-slot-commitment-shaped is fine as long as
        /// applying its diff fits in one transaction — which two writes comfortably do.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn unbounded_profile_accepts_a_multi_slot_payload_that_fits() {
            let anvil = LocalAnvil::spawn_with(&["--disable-block-gas-limit"]).await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000002002");
            set_code(&provider, consumer, gigagas_two_slot_code()).await;

            let updates = extract_state_updates_hybrid(
                &provider,
                &MuxSupport::default(),
                call_request(consumer),
                BlockId::latest(),
                consumer,
                StateEncoding::PrestateNet,
                SimProfile::Unbounded,
            )
            .await
            .expect("extraction succeeds")
            .state_updates;

            let cost = validate_unbounded_cost(
                &updates,
                0,
                SignatureType::Bls.turetzky_upper_gas_limit(),
                UNBOUNDED_PAYLOAD_GAS_BUDGET,
            )
            .expect("two writes are cheap enough to apply on-chain");
            assert_eq!(cost.stores, 2);
            assert!(cost.applied_gas_upper_bound < UNBOUNDED_PAYLOAD_GAS_BUDGET);
        }

        /// The bound that replaced the single-slot rule. A transition writing 1,000 distinct slots
        /// costs more to apply than EIP-7825 permits a single transaction to spend, so it is
        /// rejected before anything is encoded or signed.
        ///
        /// This is the case the profile actually has to catch: the off-chain compute was affordable
        /// — that is the point of lifting the limit — but the diff it produced cannot be put on
        /// chain, and signing it would create a task nobody can settle.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a local anvil; requires foundry on PATH"]
        async fn unbounded_profile_rejects_a_payload_over_the_transaction_budget() {
            let anvil = LocalAnvil::spawn_with(&["--disable-block-gas-limit"]).await;
            let provider = anvil.provider();
            let consumer = address!("0x0000000000000000000000000000000000002004");
            set_code(&provider, consumer, thousand_slot_writer_code()).await;

            let updates = extract_state_updates_hybrid(
                &provider,
                &MuxSupport::default(),
                call_request(consumer),
                BlockId::latest(),
                consumer,
                StateEncoding::PrestateNet,
                SimProfile::Unbounded,
            )
            .await
            .expect("extraction itself succeeds; only the budget gate rejects")
            .state_updates;
            assert_eq!(updates.len(), 1_000, "one Store per slot written");

            let violation = validate_unbounded_cost(
                &updates,
                0,
                SignatureType::Bls.turetzky_upper_gas_limit(),
                UNBOUNDED_PAYLOAD_GAS_BUDGET,
            )
            .expect_err("1,000 cold writes cannot fit in one transaction");
            let gas_analyzer_core::UnboundedCostViolation::PayloadTooExpensive {
                estimated,
                budget,
                stores,
            } = violation
            else {
                panic!("expected PayloadTooExpensive, got {violation:?}");
            };
            assert_eq!(stores, 1_000);
            assert!(
                estimated > budget,
                "{estimated} must exceed the {budget} budget"
            );
        }
    }

    mod tracer_equivalence {
        use super::anvil_integration::{
            addr_hex, backed_deposit_code, callee_code, caller_code, catcher_code,
            delegate_lib_code, delegate_root_code, eligible_code, hex_code, process_request,
            reverter_code, topic_hex, word_a, word_u,
        };
        use super::*;

        // ========================================================================
        // Tracer-path equivalence (gas-killer/service#521)
        //
        // An operator gets the net form's frames from one `muxTracer` request or, where its
        // endpoint refuses that, from `prestateTracer` and `callTracer` separately. Both feed the
        // task digest, so for every call shape they must encode to the same bytes. These run
        // each shape through both paths of `try_prestate_net` against a real client and compare
        // the encoded updates, not the frames: fields the encoder never reads, such as the
        // top-level `gas`, may differ.
        //
        // Anvil has no `muxTracer`, so these spawn a dev node of the client under test:
        // `GK_TRACE_CLIENT=reth` (default) or `geth`, from `$RETH_BIN` / `$GETH_BIN` or PATH.
        // Run them on every bump of the reth the fleet simulates against.
        // ========================================================================

        enum Client {
            Reth,
            Geth,
        }

        impl Client {
            fn from_env() -> Self {
                match std::env::var("GK_TRACE_CLIENT").as_deref() {
                    Ok("geth") => Client::Geth,
                    Ok("reth") | Err(_) => Client::Reth,
                    Ok(other) => panic!("GK_TRACE_CLIENT must be 'reth' or 'geth', got '{other}'"),
                }
            }
        }

        /// A dev-mode node that mines each transaction as it arrives, killed on drop.
        struct LocalTraceNode {
            child: std::process::Child,
            url: String,
            /// A funded account, which deploys the shapes.
            dev: Address,
            /// Signs deployments locally where the node will not: reth's `eth_sendTransaction`
            /// rejects a contract creation as an invalid request. `None` sends them unsigned.
            signer: Option<alloy_signer_local::PrivateKeySigner>,
            datadir: std::path::PathBuf,
        }

        /// Distinct free ports: each listener is held until all are bound, so the OS cannot hand
        /// the same port out twice.
        fn free_ports<const N: usize>() -> [u16; N] {
            let listeners: [std::net::TcpListener; N] = std::array::from_fn(|_| {
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind to pick a free port")
            });
            listeners.map(|listener| listener.local_addr().expect("local_addr").port())
        }

        impl LocalTraceNode {
            async fn spawn() -> LocalTraceNode {
                let [http, p2p, auth] = free_ports();
                let datadir = std::env::temp_dir().join(format!("gk-trace-node-{http}"));
                let dir = datadir.to_string_lossy().to_string();
                let client = Client::from_env();
                let (bin, args): (String, Vec<String>) = match client {
                    Client::Reth => (
                        std::env::var("RETH_BIN").unwrap_or_else(|_| "reth".into()),
                        [
                            "node",
                            "--dev",
                            "--datadir",
                            &dir,
                            "--http",
                            "--http.port",
                            &http.to_string(),
                            "--http.api",
                            "eth,debug,net,web3",
                            "--port",
                            &p2p.to_string(),
                            "--authrpc.port",
                            &auth.to_string(),
                            "--disable-discovery",
                            "--ipcdisable",
                        ]
                        .map(String::from)
                        .to_vec(),
                    ),
                    Client::Geth => (
                        std::env::var("GETH_BIN").unwrap_or_else(|_| "geth".into()),
                        // No --datadir: geth's dev mode then keeps the chain in memory.
                        [
                            "--dev",
                            "--http",
                            "--http.port",
                            &http.to_string(),
                            "--http.api",
                            "eth,debug,net,web3",
                            "--port",
                            &p2p.to_string(),
                            "--authrpc.port",
                            &auth.to_string(),
                            "--nodiscover",
                            "--ipcdisable",
                        ]
                        .map(String::from)
                        .to_vec(),
                    ),
                };
                let log_path = datadir.with_extension("log");
                let log = std::fs::File::create(&log_path).expect("create the node log");
                let child = std::process::Command::new(&bin)
                    .args(&args)
                    .stdout(log.try_clone().expect("clone the node log"))
                    .stderr(log)
                    .spawn()
                    .unwrap_or_else(|e| {
                        let _ = std::fs::remove_file(&log_path);
                        panic!("failed to spawn `{bin}`: {e}")
                    });
                // Owned from here, so a node that never becomes ready is still killed and its
                // datadir and log removed when the panic below unwinds.
                let mut node = LocalTraceNode {
                    child,
                    url: format!("http://127.0.0.1:{http}"),
                    dev: Address::ZERO,
                    signer: None,
                    datadir,
                };
                let provider = node.provider();
                let mut last_err = None;
                for _ in 0..300 {
                    let ready = match client {
                        // reth's dev chain prefunds the standard test mnemonic's accounts.
                        Client::Reth => provider.get_chain_id().await.map(|_| {
                            let signer: alloy_signer_local::PrivateKeySigner =
                                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"
                                    .parse()
                                    .expect("the first test-mnemonic key");
                            (signer.address(), Some(signer))
                        }),
                        // geth's dev account is created per run and unlocked.
                        Client::Geth => provider
                            .raw_request::<_, Vec<Address>>("eth_accounts".into(), ())
                            .await
                            .map(|accounts| (accounts.first().copied().unwrap_or_default(), None)),
                    };
                    match ready {
                        Ok((dev, signer)) if dev != Address::ZERO => {
                            node.dev = dev;
                            node.signer = signer;
                            return node;
                        }
                        Ok(_) => last_err = Some("no dev account yet".to_string()),
                        Err(e) => last_err = Some(e.to_string()),
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                let tail: Vec<&str> = log.lines().rev().take(20).collect();
                panic!(
                    "`{bin}` did not become ready within 30s; last error: {last_err:?}\n{}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }

            fn provider(&self) -> RootProvider<Ethereum> {
                RootProvider::<Ethereum>::new_http(Url::parse(&self.url).expect("valid url"))
            }

            /// Deploys creation code from the dev account and returns the new address.
            async fn deploy(&self, creation: Vec<u8>) -> Address {
                let receipt = self.transact(TxKind::Create, creation).await;
                receipt["contractAddress"]
                    .as_str()
                    .unwrap_or_else(|| panic!("no contract address in {receipt}"))
                    .parse()
                    .expect("an address")
            }

            /// Sends `input` to `to` from the dev account, for a shape's setup calls.
            async fn send(&self, to: Address, input: Vec<u8>) {
                self.transact(TxKind::Call(to), input).await;
            }

            /// Mines a transaction from the dev account and returns its successful receipt.
            async fn transact(&self, kind: TxKind, input: Vec<u8>) -> serde_json::Value {
                let provider = self.provider();
                let hash: B256 = match &self.signer {
                    Some(signer) => {
                        use alloy::eips::eip2718::Encodable2718;
                        use alloy_consensus::{SignableTransaction, TxEnvelope, TxLegacy};
                        use alloy_signer::SignerSync;

                        let input = Bytes::from(input);
                        let gas_limit = provider
                            .estimate_gas(TransactionRequest {
                                to: Some(kind),
                                ..TransactionRequest::default()
                                    .from(self.dev)
                                    .input(input.clone().into())
                            })
                            .await
                            .expect("eth_estimateGas");
                        let tx = TxLegacy {
                            chain_id: Some(provider.get_chain_id().await.expect("eth_chainId")),
                            nonce: provider
                                .get_transaction_count(self.dev)
                                .pending()
                                .await
                                .expect("eth_getTransactionCount"),
                            gas_price: provider.get_gas_price().await.expect("eth_gasPrice") * 2,
                            gas_limit: gas_limit * 2,
                            to: kind,
                            value: U256::ZERO,
                            input,
                        };
                        let signature = signer
                            .sign_hash_sync(&tx.signature_hash())
                            .expect("sign the transaction");
                        let raw = TxEnvelope::Legacy(tx.into_signed(signature)).encoded_2718();
                        provider
                            .raw_request("eth_sendRawTransaction".into(), (Bytes::from(raw),))
                            .await
                            .expect("eth_sendRawTransaction")
                    }
                    None => {
                        let mut tx = serde_json::json!({
                            "from": self.dev,
                            "data": format!("0x{}", alloy::hex::encode(input)),
                        });
                        if let TxKind::Call(to) = kind {
                            tx["to"] = serde_json::json!(to);
                        }
                        provider
                            .raw_request("eth_sendTransaction".into(), (tx,))
                            .await
                            .expect("eth_sendTransaction")
                    }
                };
                let mut receipt = serde_json::Value::Null;
                let mut last_err = None;
                for _ in 0..300 {
                    // geth answers "transaction indexing is in progress" for a while after start.
                    match provider
                        .raw_request::<_, serde_json::Value>(
                            "eth_getTransactionReceipt".into(),
                            (hash,),
                        )
                        .await
                    {
                        Ok(found) => receipt = found,
                        Err(e) => last_err = Some(e.to_string()),
                    }
                    if !receipt.is_null() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                assert!(
                    !receipt.is_null(),
                    "no receipt for {hash} within 15s; last error: {last_err:?}"
                );
                assert_eq!(receipt["status"], "0x1", "transaction reverted: {receipt}");
                receipt
            }

            /// Deploys `runtime` as is, through a constructor that only returns it.
            async fn deploy_runtime(&self, runtime: Bytes) -> Address {
                self.deploy_runtime_seeded(runtime, &[]).await
            }

            /// Deploys `runtime` with `(slot, value)` stored by the constructor, so a traced call
            /// can find a slot already set, as the anvil suite does with `anvil_setStorageAt`.
            async fn deploy_runtime_seeded(&self, runtime: Bytes, seeds: &[(u8, u8)]) -> Address {
                let len = u16::try_from(runtime.len()).expect("runtime under 64 KiB");
                // PUSH1 value; PUSH1 slot; SSTORE per seed, 5 bytes each.
                let mut creation: Vec<u8> = seeds
                    .iter()
                    .flat_map(|&(slot, value)| [0x60, value, 0x60, slot, 0x55])
                    .collect();
                let offset = u8::try_from(creation.len() + 12).expect("a short constructor");
                // PUSH2 len; DUP1; PUSH1 offset; PUSH1 0; CODECOPY; PUSH1 0; RETURN — 12 bytes.
                creation.push(0x61);
                creation.extend_from_slice(&len.to_be_bytes());
                creation
                    .extend_from_slice(&[0x80, 0x60, offset, 0x60, 0x00, 0x39, 0x60, 0x00, 0xf3]);
                creation.extend_from_slice(&runtime);
                let address = self.deploy(creation).await;
                for &(slot, value) in seeds {
                    let stored = self
                        .provider()
                        .get_storage_at(address, U256::from(slot))
                        .await
                        .expect("eth_getStorageAt");
                    assert_eq!(
                        stored,
                        U256::from(value),
                        "seed of slot {slot} did not land"
                    );
                }
                address
            }

            async fn deploy_fixture(&self, creation_hex: &str, args: &[[u8; 32]]) -> Address {
                let mut creation =
                    alloy::hex::decode(creation_hex.trim()).expect("valid creation hex");
                for word in args {
                    creation.extend_from_slice(word);
                }
                self.deploy(creation).await
            }
        }

        impl Drop for LocalTraceNode {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_dir_all(&self.datadir);
                let _ = std::fs::remove_file(self.datadir.with_extension("log"));
            }
        }

        /// SSTORE(1,1); CALL(self, data 0x01); SSTORE(3,3); STOP. On the reentrant call:
        /// SSTORE(2,2); LOG1(topic 0xee); STOP.
        fn reentrant_code() -> Bytes {
            hex_code(&format!(
                "36 6022 57 6001600155 6001600053 60006000600160006000 30 5a f1 50 6003600355 00 \
                 5b 6002600255 7f{}60006000a1 00",
                topic_hex(0xee),
            ))
        }

        /// CALL(callee) twice, logging between, so logs and writes interleave across frames.
        fn twice_caller_code(callee: Address) -> Bytes {
            hex_code(&format!(
                "60006000600060006000 73{a} 5af150 7f{t}60006000a1 60006000600060006000 73{a} 5af150 \
                 6001600455 00",
                a = addr_hex(callee),
                t = topic_hex(0xab),
            ))
        }

        /// Sums 100..1 in a loop, then SSTORE(0, sum); STOP: compute with one write, the
        /// array-summation example's shape.
        fn summing_loop_code() -> Bytes {
            hex_code("6000 6064 5b 80 91 01 90 6001 90 03 80 6004 57 50 6000 55 00")
        }

        /// `sig`'s selector followed by `words`, already ABI-encoded.
        fn calldata(sig: &str, words: &[[u8; 32]]) -> Vec<u8> {
            let mut data = alloy::primitives::keccak256(sig.as_bytes())[..4].to_vec();
            for word in words {
                data.extend_from_slice(word);
            }
            data
        }

        struct Shape {
            name: &'static str,
            request: TransactionRequest,
            consumer: Address,
            /// Pinned so the suite cannot silently stop comparing bytes: a shape that falls back
            /// to struct logs compares only whether both paths agreed to fall back.
            net_form: bool,
        }

        fn request_to(node: &LocalTraceNode, to: Address) -> TransactionRequest {
            TransactionRequest::default()
                .from(node.dev)
                .to(to)
                .gas_limit(3_000_000)
        }

        async fn shapes(node: &LocalTraceNode) -> Vec<Shape> {
            let mut shapes = Vec::new();
            let mut add = |name, request: TransactionRequest, consumer, net_form| {
                shapes.push(Shape {
                    name,
                    request,
                    consumer,
                    net_form,
                })
            };

            // Slot 5 is seeded so the call's SSTORE(5,0) deletes it: diff mode shows a deletion by
            // leaving the slot out of `post`, the case the two paths are likeliest to differ on.
            let eligible = node.deploy_runtime_seeded(eligible_code(), &[(5, 1)]).await;
            add(
                "writes, a net-zero write, a deletion and a log",
                request_to(node, eligible),
                eligible,
                true,
            );

            let summing = node.deploy_runtime(summing_loop_code()).await;
            add(
                "compute loop, then one write",
                request_to(node, summing),
                summing,
                true,
            );

            let lib = node.deploy_runtime(delegate_lib_code()).await;
            let root = node.deploy_runtime(delegate_root_code(lib)).await;
            add(
                "delegatecall with logs either side",
                request_to(node, root),
                root,
                true,
            );

            let callee = node.deploy_runtime(callee_code()).await;
            let caller = node.deploy_runtime(caller_code(callee)).await;
            add(
                "call into another contract",
                request_to(node, caller),
                caller,
                false,
            );

            let twice = node.deploy_runtime(twice_caller_code(callee)).await;
            add(
                "logs between two subcalls",
                request_to(node, twice),
                twice,
                false,
            );

            let reverter = node.deploy_runtime(reverter_code()).await;
            let catcher = node.deploy_runtime(catcher_code(reverter)).await;
            add(
                "caught reverted delegatecall",
                request_to(node, catcher),
                catcher,
                true,
            );

            let reentrant = node.deploy_runtime(reentrant_code()).await;
            add(
                "reentrant self-call",
                request_to(node, reentrant),
                reentrant,
                false,
            );

            let deposit = node.deploy_runtime(backed_deposit_code()).await;
            add(
                "self-call carrying value",
                request_to(node, deposit).value(U256::from(1_000u64)),
                deposit,
                false,
            );

            // The service e2e's example contracts, compiled at the refs its e2e workflow pins
            // (`forge inspect <C> bytecode`): OnchainLife from gas-killer/example-contracts, the
            // rest from gas-killer/solidity-sdk. Each is called the way that workflow calls it.
            let registry = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/SchnorrStakeRegistry.hex"),
                    &[word_u(2), word_u(3), word_a(node.dev), word_u(0)],
                )
                .await;
            let avs = address!("0x0000000000000000000000000000000000000a75");

            // A glider in board word 0, as the e2e seeds it. One generation is ~16.5M gas.
            let glider: U256 = "2381976568446569244317409228317215686658"
                .parse()
                .expect("a decimal word");
            let mut life_args = vec![word_a(avs), word_a(registry), glider.to_be_bytes()];
            life_args.extend([[0u8; 32]; 15]);
            let life = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/examples/OnchainLife.hex"),
                    &life_args,
                )
                .await;
            add(
                "OnchainLife: one generation",
                request_to(node, life)
                    .gas_limit(25_000_000)
                    .input(Bytes::from(calldata("step(uint32)", &[word_u(1)])).into()),
                life,
                true,
            );

            let summation = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/examples/ArraySummation.hex"),
                    &[
                        word_a(avs),
                        word_a(registry),
                        word_u(100),
                        word_u(1000),
                        word_u(42),
                    ],
                )
                .await;
            add(
                "ArraySummation: sum([0, 1, 2])",
                request_to(node, summation).input(
                    Bytes::from(calldata(
                        "sum(uint256[])",
                        &[word_u(0x20), word_u(3), word_u(0), word_u(1), word_u(2)],
                    ))
                    .into(),
                ),
                summation,
                true,
            );

            let observer = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/examples/ReentrantObserver.hex"),
                    &[],
                )
                .await;
            let checkpoint = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/examples/ReentrantCheckpoint.hex"),
                    &[word_a(avs), word_a(registry), word_a(observer)],
                )
                .await;
            add(
                "ReentrantCheckpoint: advance, re-entered by its observer",
                request_to(node, checkpoint).input(Bytes::from(calldata("advance()", &[])).into()),
                checkpoint,
                false,
            );

            let relay = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/CycleRelay.hex"),
                    &[word_a(avs), word_a(registry)],
                )
                .await;
            let cycle_root = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/CycleRoot.hex"),
                    &[word_a(avs), word_a(registry), word_a(relay), word_u(1000)],
                )
                .await;
            node.send(relay, calldata("setRoot(address)", &[word_a(cycle_root)]))
                .await;
            add(
                "nested cycle: root, relay, back into root",
                request_to(node, cycle_root).input(Bytes::from(calldata("start()", &[])).into()),
                cycle_root,
                false,
            );

            let gateway = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/DepositGateway.hex"),
                    &[word_a(avs), word_a(registry), word_u(1000)],
                )
                .await;
            add(
                "nested deposit: gateway forwarding ETH to its vault",
                request_to(node, gateway)
                    .value(U256::from(10_000_000_000_000_000u64))
                    .input(Bytes::from(calldata("deposit(address)", &[word_a(node.dev)])).into()),
                gateway,
                false,
            );

            let ledger = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/NestedLedger.hex"),
                    &[word_a(avs), word_a(registry), word_u(3)],
                )
                .await;
            let vault = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/NestedVault.hex"),
                    &[word_a(avs), word_a(registry), word_a(ledger)],
                )
                .await;
            let router = node
                .deploy_fixture(
                    include_str!("../tests/fixtures/nested/NestedRouter.hex"),
                    &[word_a(avs), word_a(registry), word_a(vault)],
                )
                .await;
            add(
                "nested chain: router, vault, ledger",
                process_request(router, 4).from(node.dev),
                router,
                false,
            );

            shapes
        }

        /// The encoded updates one path produces, or `None` where the net form falls back.
        async fn encode_via(
            provider: &RootProvider<Ethereum>,
            mux: &MuxSupport,
            shape: &Shape,
        ) -> Option<Bytes> {
            try_prestate_net(
                provider,
                mux,
                &shape.request,
                BlockId::latest(),
                shape.consumer,
                SimProfile::Chain,
            )
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", shape.name))
            .map(|updates| encode_state_updates_to_abi(&updates))
        }

        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "spawns a reth or geth dev node; run with --ignored"]
        async fn test_mux_and_separate_tracers_encode_the_same_updates() {
            let node = LocalTraceNode::spawn().await;
            let provider = node.provider();
            let mut differences = Vec::new();
            for shape in shapes(&node).await {
                // A reverting call falls back on both paths too, so a broken fixture would pass
                // as an agreement unless the call itself is held to succeed.
                provider
                    .call(shape.request.clone())
                    .await
                    .unwrap_or_else(|e| panic!("{}: the call reverts: {e}", shape.name));
                let mux = MuxSupport::default();
                let muxed = encode_via(&provider, &mux, &shape).await;
                assert!(
                    !mux.is_paused() && mux.rejections.load(Ordering::Relaxed) == 0,
                    "{}: the node did not serve muxTracer, so nothing was compared",
                    shape.name
                );
                let separate_only = MuxSupport::default();
                separate_only.pause();
                let separate = encode_via(&provider, &separate_only, &shape).await;
                assert_eq!(
                    muxed.is_some(),
                    shape.net_form,
                    "{}: expected net form {}",
                    shape.name,
                    shape.net_form
                );
                if muxed != separate {
                    differences.push(format!(
                        "{}:\n  muxTracer: {muxed:?}\n  separate:  {separate:?}",
                        shape.name
                    ));
                }
            }
            assert!(
                differences.is_empty(),
                "tracer paths encode differently:\n{}",
                differences.join("\n")
            );
        }
    }

    /// The net form is byte-different from both struct-log encodings, so it must never be produced
    /// under an encoding that did not ask for it — that is what would fork the task digest across a
    /// fleet whose nodes differ in tracer support.
    #[test]
    fn only_prestate_net_encoding_signs_the_net_form() {
        assert!(StateEncoding::PrestateNet.signs_prestate_net());
        assert!(!StateEncoding::Legacy.signs_prestate_net());
        assert!(!StateEncoding::Canonical.signs_prestate_net());
    }

    /// Calls with no net form fall back to a struct-log encoder within the same encoding. Legacy keeps
    /// its own; PrestateNet pairs with Canonical so both of its representations stay revert-aware.
    #[test]
    fn struct_log_encoder_pairs_with_the_selected_encoding() {
        assert_eq!(
            StateEncoding::Legacy.struct_log_encoder(),
            StructLogEncoder::Legacy
        );
        assert_eq!(
            StateEncoding::Canonical.struct_log_encoder(),
            StructLogEncoder::Canonical
        );
        assert_eq!(
            StateEncoding::PrestateNet.struct_log_encoder(),
            StructLogEncoder::Canonical
        );
    }

    /// Adding an encoding must not change what an existing deployment signs.
    #[test]
    fn default_encoding_is_legacy() {
        assert_eq!(StateEncoding::default(), StateEncoding::Legacy);
    }
}
