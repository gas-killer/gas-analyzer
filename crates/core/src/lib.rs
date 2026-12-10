//! Core module containing shared types, encoding, and constants.
//!
//! This crate provides the foundational types and utilities used
//! by both native and WASM implementations. It contains only pure
//! computation - no async, no I/O, no RPC calls.

pub mod constants;
pub mod encoding;
pub mod heuristic;
pub mod nested;
pub mod observe;
pub mod opcode_report;
pub mod prestate;
pub mod sim_profile;
mod stateless;
mod taint;
pub mod trace;
pub mod types;

// Re-export commonly used items
pub use encoding::{
    SignatureType, TURETZKY_UPPER_GAS_LIMIT_BLS, TURETZKY_UPPER_GAS_LIMIT_SCHNORR,
    encode_state_updates_to_abi, encode_state_updates_to_sol,
};
pub use heuristic::{
    BASE_TX_COST, CALLDATA_NONZERO_BYTE_COST, CALLDATA_ZERO_BYTE_COST, LOG_BASE_COST,
    LOG_DATA_COST_PER_BYTE, LOG_TOPIC_COST, MAX_REFUND_QUOTIENT, TraceOperations, calldata_gas,
    estimate_gas_from_operations, estimate_gas_from_state_updates,
    extract_operation_counts_from_trace,
};
pub use observe::{
    drop_unresolved_code_sizes, is_code_marker, pin_stateless_reads, resolve_code_sizes,
    unpin_stateless_reads, unresolved_code_accounts, unresolved_code_sizes,
};
pub use opcode_report::{OpcodeCategory, OpcodeReport, Treatment, Usage, opcode_report};
pub use prestate::{
    OBSERVATION_SCAN_STEP_LIMIT, OBSERVATION_TRACER, PrestateEligibility,
    build_state_updates_from_prestate, classify_prestate_eligibility, frame_failure,
    opcode_observation, static_observation,
};
pub use sim_profile::{
    SimProfile, UNBOUNDED_BLOCK_GAS_LIMIT, UNBOUNDED_COLD_SSTORE_COST,
    UNBOUNDED_PAYLOAD_GAS_BUDGET, UNBOUNDED_TX_GAS_LIMIT, UnboundedCost, UnboundedCostViolation,
    estimate_applied_payload_gas, validate_unbounded_cost, validate_unbounded_tree_cost,
};
pub use trace::{
    EvmFailure, TraceExtract, compute_state_updates, compute_state_updates_canonical, copy_memory,
    ensure_call_succeeded, parse_trace_memory,
};
pub use types::{
    DummyExternal, GAS_KILLER_SDK_INTERFACE_ID, IStateUpdateTypes, Opcode, RevertingContext,
    SimpleStorage, StateUpdate, StateUpdateType, StateUpdates,
};
