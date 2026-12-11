//! Nested settlement: one quorum signature over a Merkle root authorizes a tree of frames
//! across SDK-enabled contracts, each applied by the contract it belongs to.
//!
//! [`compute_frame_tree_canonical`] generalizes the canonical-checkpoint encoder from one
//! target to a tree of targets: a `CALL` into an eligible SDK callee becomes a `NESTED` op in
//! the caller's program, and the callee's part of the trace becomes the callee's own program.
//! [`encode_frame_tree`] then hashes every frame into a leaf, builds the tree the quorum signs,
//! and produces the witnesses the on-chain settlement passes down the call stack.
//!
//! Everything here must match solidity-sdk's `NestedFrames` library and `GasKillerSDK`
//! byte for byte: the leaves are what the quorum signs and what each frame recomputes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256, b256, keccak256};
use alloy_rpc_types::trace::geth::{DefaultFrame, StructLog};
use alloy_sol_types::{SolValue, sol};
use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

pub use crate::encoding::encode_state_updates_to_abi as encoded_program;
use crate::heuristic::{BASE_TX_COST, COLD_ACCOUNT_ACCESS_COST};
use crate::observe::{
    Await, Deployments, ExitData, PendingRead, call_check, call_pin, charge_stateless_read,
    code_check, dedupe_checks, is_precompile, self_reads, stack_top, static_check,
};
use crate::sim_profile::STATE_TRACKER_SLOT;
use crate::stateless::StatelessReads;
use crate::taint::Usage;
use crate::trace::{append_state_update_from_struct_log, callee_gas};
use crate::types::Opcode;
pub use crate::types::{IStateUpdateTypes, StateUpdate};

/// `keccak256("gaskiller.nested.leaf.v1")`
pub const NESTED_LEAF_TAG: B256 =
    b256!("0x292ca629b989c44a85e556e7c24acc26f9ab093b2b23c689f951e91718228c18");
/// `keccak256("gaskiller.nested.expiry.v1")`
pub const EXPIRY_LEAF_TAG: B256 =
    b256!("0xc5763e3656f5ee85e7416218ca476fe6364ba9f67d13b29c7331d1d1131dd88a");
/// The only frame mode the SDK accepts today: transition-counter pinning.
pub const FRAME_MODE: u8 = 0;

sol! {
    /// solidity-sdk's `Authorization`: an EIP-7702 authorization tuple, as signed.
    #[derive(Debug, PartialEq, Eq)]
    struct Authorization {
        uint256 chainId;
        address delegate;
        uint64 nonce;
        uint8 yParity;
        uint256 r;
        uint256 s;
    }

    /// `NestedFrames.nestedLeaf`'s preimage, field for field.
    struct NestedLeafPreimage {
        bytes32 tag;
        uint256 chainId;
        address target;
        uint256 transitionIndex;
        address caller;
        uint256 value;
        bytes32 calldataHash;
        uint8 mode;
        bytes storageUpdates;
    }

    /// The unsigned data a parent passes to a child alongside the child's leaf hash.
    struct Witness {
        bytes32 calldataHash;
        bytes storageUpdates;
        bytes32[] proof;
        bytes[] children;
    }
}

// ============================================================================
// Leaves and tree
// ============================================================================

fn sha256(data: &[u8]) -> B256 {
    B256::from_slice(&Sha256::digest(data))
}

/// First word of every single-transition digest, solidity-sdk v0.3.0's
/// `TransitionDigest.VERSION`: `keccak256("gas-killer/transition-digest/v0.3.0")`. It keeps these
/// digests apart from every earlier encoding: without it, the six-word no-value head is as long as
/// v0.2.0's with-value head, and the two could be byte-identical.
pub const TRANSITION_DIGEST_VERSION: B256 =
    b256!("0x759240d1f4b5ca8d389d48ae09f09f59bf07e4fe7c14e2e8b5b74d5e5796d7d4");

/// The commitment to a transition's traced inputs that the quorum signs inside the digest:
/// `keccak256(abi.encode(caller, anchorBlockNumber, anchorBlockHash, keccak256(calldata),
/// gasLimit, blockGasLimit, authorizationsHash))`, as solidity-sdk v0.3.0's
/// `TransitionDigest.inputsHash`. It lets a wrong transition be re-executed from its signed
/// inputs and attributed to its signers. Besides the caller, anchor block and calldata, it covers
/// the gas limits the call ran under (zero for the chain's own) and its EIP-7702 authorizations
/// ([`authorizations_hash`]). `msg.value` and the selector are bound by the root leaf instead.
///
/// It does **not** yet cover every request field the trace can depend on: the gas price
/// (`GASPRICE`, solidity-sdk#131), the access list (warm/cold costs, solidity-sdk#132), blob
/// versioned hashes (`BLOBHASH`, solidity-sdk#133) and the nonce (self-sponsored 7702 validity,
/// solidity-sdk#134). A request that sets them is traced with them, but a replay from this
/// preimage won't see them.
#[allow(clippy::too_many_arguments)]
pub fn inputs_hash(
    caller: Address,
    block_number: u64,
    block_hash: B256,
    calldata_hash: B256,
    gas_limit: u64,
    block_gas_limit: u64,
    authorizations_hash: B256,
) -> B256 {
    keccak256(
        (
            caller,
            U256::from(block_number),
            block_hash,
            calldata_hash,
            U256::from(gas_limit),
            U256::from(block_gas_limit),
            authorizations_hash,
        )
            .abi_encode_params(),
    )
}

/// `TransitionDigest.authorizationsHash`: `keccak256(abi.encode(authorizations))` in signed
/// order, or zero for none.
pub fn authorizations_hash(authorizations: &[Authorization]) -> B256 {
    if authorizations.is_empty() {
        return B256::ZERO;
    }
    keccak256((authorizations.to_vec(),).abi_encode_params())
}

/// The root frame's leaf: the single-transition digest for the `msg.value` the tree settles
/// with, led by `TRANSITION_DIGEST_VERSION`, with the chain id after the transition index and the
/// inputs commitment after the selector. A zero value uses the no-value encoding and any other
/// value the same encoding with `value` appended, as solidity-sdk v0.3.0's
/// `NestedFrames.rootLeaf` (through `TransitionDigest`) does.
pub fn root_leaf(
    transition_index: U256,
    chain_id: u64,
    target: Address,
    selector: FixedBytes<4>,
    inputs_hash: B256,
    program: &Bytes,
    value: U256,
) -> B256 {
    let chain_id = U256::from(chain_id);
    if value.is_zero() {
        return sha256(
            &(
                TRANSITION_DIGEST_VERSION,
                transition_index,
                chain_id,
                target,
                selector,
                inputs_hash,
                program.clone(),
            )
                .abi_encode_params(),
        );
    }
    sha256(
        &(
            TRANSITION_DIGEST_VERSION,
            transition_index,
            chain_id,
            target,
            selector,
            inputs_hash,
            program.clone(),
            value,
        )
            .abi_encode_params(),
    )
}

/// A callee frame's leaf.
pub fn nested_leaf(
    chain_id: u64,
    target: Address,
    transition_index: U256,
    caller: Address,
    value: U256,
    calldata_hash: B256,
    program: &Bytes,
) -> B256 {
    sha256(
        &NestedLeafPreimage {
            tag: NESTED_LEAF_TAG,
            chainId: U256::from(chain_id),
            target,
            transitionIndex: transition_index,
            caller,
            value,
            calldataHash: calldata_hash,
            mode: FRAME_MODE,
            storageUpdates: program.clone(),
        }
        .abi_encode_params(),
    )
}

/// The leaf that bounds when a tree may settle.
pub fn expiry_leaf(chain_id: u64, root_contract: Address, expiry_block: u64) -> B256 {
    sha256(
        &(
            EXPIRY_LEAF_TAG,
            U256::from(chain_id),
            root_contract,
            U256::from(expiry_block),
        )
            .abi_encode_params(),
    )
}

/// OpenZeppelin `MerkleProof`'s commutative pair hash.
pub fn hash_pair(a: B256, b: B256) -> B256 {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(lo.as_slice());
    buf[32..].copy_from_slice(hi.as_slice());
    keccak256(buf)
}

/// Pairs adjacent nodes level by level; an odd last node moves up unchanged. Leaves are
/// never sorted: their order is execution order.
fn up(level: &[B256]) -> Vec<B256> {
    level
        .chunks(2)
        .map(|pair| match pair {
            [a, b] => hash_pair(*a, *b),
            [a] => *a,
            _ => unreachable!("chunks(2) yields one or two nodes"),
        })
        .collect()
}

pub fn merkle_root(leaves: &[B256]) -> Result<B256> {
    if leaves.is_empty() {
        bail!("a tree needs at least one leaf");
    }
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        level = up(&level);
    }
    Ok(level[0])
}

pub fn merkle_proof(leaves: &[B256], mut index: usize) -> Result<Vec<B256>> {
    if index >= leaves.len() {
        bail!("leaf {index} is outside a tree of {}", leaves.len());
    }
    let mut proof = Vec::new();
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        if let Some(sibling) = level.get(index ^ 1) {
            proof.push(*sibling);
        }
        level = up(&level);
        index /= 2;
    }
    Ok(proof)
}

// ============================================================================
// Frame tree
// ============================================================================

/// One frame's program and everything its leaf binds.
#[derive(Debug, Clone)]
pub struct FrameProgram {
    pub target: Address,
    /// The frame's signed parent; zero for the root frame, which anyone may submit.
    pub caller: Address,
    pub value: U256,
    /// Hash of the native call this frame stands in for; recorded for fraud proofs.
    pub calldata_hash: B256,
    /// The target's transition count before this frame, read from the trace. `None` only
    /// for a root frame that never incremented its counter.
    pub transition_index: Option<U256>,
    /// The program, with each `NESTED` op's `childLeaf` still zero.
    pub updates: Vec<StateUpdate>,
    /// Child frame ids, in the order of this program's `NESTED` ops.
    pub children: Vec<usize>,
}

/// A trace split into per-frame programs, in execution (depth-first pre-order) order with
/// the root frame first.
#[derive(Debug)]
pub struct FrameTreeExtract {
    pub frames: Vec<FrameProgram>,
    pub skipped_opcodes: HashSet<Opcode>,
    /// Gas of every `CALL` op that replays natively, across all frames.
    pub call_gas_total: u64,
    /// The part of `call_gas_total` spent inside the callees, without the `CALL` opcodes' own
    /// cost: what a simulation that runs those `CALL`s into code-less accounts misses. As walked:
    /// a caller that pins stateless reads by code takes their gas off `call_gas_total` only (see
    /// `observe::resolve_code_sizes`), so this keeps it. Only pricers that check every read by
    /// running it use this.
    pub callee_gas_total: u64,
    /// Gas of every `CREATE`/`CREATE2` op the kept programs replay, initcode execution and code
    /// deposit included. Kept apart from `call_gas_total`, as in [`TraceExtract`], so creates are
    /// budgeted on their own.
    ///
    /// [`TraceExtract`]: crate::trace::TraceExtract
    pub create_gas_total: u64,
    /// Every contract whose transition counter the trace moves: the contracts a settlement
    /// pins, whether they are nested frames or run natively inside a `CALL`.
    pub counter_moves: BTreeSet<Address>,
}

/// Prices whether replaying a callee's frame beats running it natively.
///
/// Native execution and replay both pay the frame's storage writes and logs, so the
/// comparison is the frame's remaining native gas (its computation) against what nesting
/// adds: a fixed per-frame cost (registry lookup, parent check, proof, decode) plus the
/// witness bytes, paid once as calldata and again per ancestor that copies them down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestingCostModel {
    pub frame_overhead_gas: u64,
    pub witness_byte_gas: u64,
    pub witness_byte_gas_per_level: u64,
}

/// Version 1 of the nesting cost model. The fixed overhead is the per-frame cost measured in
/// solidity-sdk's `NestedChain` example (17k–23k); changing any value changes which frames
/// nest, and so the signed bytes, so a change needs a fleet-wide rollout.
pub const NESTING_COST_MODEL_V1: NestingCostModel = NestingCostModel {
    frame_overhead_gas: 20_000,
    witness_byte_gas: 16,
    witness_byte_gas_per_level: 1,
};

/// Proof words assumed when sizing a witness before the tree exists (a 256-leaf tree).
const ESTIMATED_PROOF_WORDS: usize = 8;
/// ABI head of an encoded witness: offset, calldata hash, three offsets, three lengths.
const WITNESS_HEAD_BYTES: usize = 8 * 32;

/// How the trace treated a `CALL` into a callee, for the eligibility rule.
#[derive(Debug, Clone, Copy)]
enum Bump {
    /// No storage write, external call or log in the callee's own scope yet.
    Undecided,
    /// The callee's first effect incremented its counter to `index + 1`.
    First(U256),
    /// Something else came first, or no increment happened.
    Disqualified,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    bump: Bump,
    /// `TSTORE` / `SELFDESTRUCT` in the callee's scope: unsupported in a program, so the
    /// frame stays a `CALL` where it already replays natively.
    unsupported_op: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Root,
    Call(usize),
}

/// Pre-pass deciding which `CALL`s could become nested frames, and the root's index.
///
/// A callee frame qualifies when the first storage write, external call or log in its own
/// scope (the frame plus its `DELEGATECALL`/`CALLCODE` descendants) is the increment of its
/// transition counter. On replay `applyNested` increments first, so anything observable
/// before the increment natively would happen in a different order. This needs the whole
/// callee frame, which the main walker has not seen when it reaches the `CALL`.
fn scan_candidates(
    logs: &[StructLog],
    root: Address,
) -> Result<(HashMap<usize, Candidate>, Option<U256>)> {
    struct ScanFrame {
        depth: u64,
        ctx: Option<Address>,
        scope: Option<Scope>,
    }
    struct Pending {
        parent_depth: u64,
        ctx: Option<Address>,
        scope: Option<Scope>,
    }

    let mut candidates: HashMap<usize, Candidate> = HashMap::new();
    let mut root_index = None;
    let mut frames = vec![ScanFrame {
        depth: 1,
        ctx: Some(root),
        scope: Some(Scope::Root),
    }];
    let mut pending: Option<Pending> = None;

    for (i, log) in logs.iter().enumerate() {
        let depth = log.depth;
        // Both walkers pop back to the log's depth, so a depth below the root's would pop it
        // and never stop. Rejecting it here also covers split_frame_tree, which runs this first.
        if depth == 0 {
            bail!("struct log at {i} has depth 0; the root frame is depth 1");
        }
        if let Some(p) = pending.take() {
            if depth == p.parent_depth + 1 {
                frames.push(ScanFrame {
                    depth,
                    ctx: p.ctx,
                    scope: p.scope,
                });
            } else if let Some(Scope::Call(call)) = p.scope {
                candidates.remove(&call);
            }
        }
        while frames.last().map(|f| f.depth).unwrap_or(1) > depth {
            frames.pop();
        }
        let cur = frames.last().expect("root frame must remain");
        let (ctx, scope) = (cur.ctx, cur.scope);
        if log.error.is_some() {
            continue;
        }
        let stack = log.stack.as_deref().unwrap_or_default();
        let top = |n: usize| stack.get(stack.len().wrapping_sub(1 + n)).copied();

        let op = log.op.as_ref();
        match op {
            "SSTORE" => {
                let (Some(slot), Some(value)) = (top(0), top(1)) else {
                    bail!("SSTORE log at {i} has a short stack");
                };
                let tracker = B256::from(slot) == STATE_TRACKER_SLOT;
                match scope {
                    Some(Scope::Root) if tracker && root_index.is_none() => {
                        root_index = Some(value.saturating_sub(U256::from(1)));
                    }
                    Some(Scope::Call(call)) => {
                        if let Some(c) = candidates.get_mut(&call)
                            && matches!(c.bump, Bump::Undecided)
                        {
                            c.bump = if tracker {
                                Bump::First(value.saturating_sub(U256::from(1)))
                            } else {
                                Bump::Disqualified
                            };
                        }
                    }
                    _ => {}
                }
            }
            "TSTORE" | "SELFDESTRUCT" => {
                if let Some(Scope::Call(call)) = scope
                    && let Some(c) = candidates.get_mut(&call)
                {
                    c.unsupported_op = true;
                }
            }
            _ => {}
        }

        let observable = matches!(
            op,
            "CALL"
                | "STATICCALL"
                | "CREATE"
                | "CREATE2"
                | "LOG0"
                | "LOG1"
                | "LOG2"
                | "LOG3"
                | "LOG4"
        );
        if observable
            && let Some(Scope::Call(call)) = scope
            && let Some(c) = candidates.get_mut(&call)
            && matches!(c.bump, Bump::Undecided)
        {
            c.bump = Bump::Disqualified;
        }

        let callee = || top(1).map(|v| Address::from_word(v.into()));
        pending = match op {
            "CALL" => {
                candidates.insert(
                    i,
                    Candidate {
                        bump: Bump::Undecided,
                        unsupported_op: false,
                    },
                );
                Some(Pending {
                    parent_depth: depth,
                    ctx: callee(),
                    scope: Some(Scope::Call(i)),
                })
            }
            "STATICCALL" => Some(Pending {
                parent_depth: depth,
                ctx: callee(),
                scope: None,
            }),
            "DELEGATECALL" | "CALLCODE" => Some(Pending {
                parent_depth: depth,
                ctx,
                scope,
            }),
            "CREATE" | "CREATE2" => Some(Pending {
                parent_depth: depth,
                ctx: None,
                scope: None,
            }),
            _ => None,
        };
    }
    Ok((candidates, root_index))
}

struct ProgramState {
    target: Address,
    caller: Address,
    value: U256,
    calldata_hash: B256,
    transition_index: Option<U256>,
    parent: Option<usize>,
    updates: Option<Vec<StateUpdate>>,
    children: Vec<usize>,
    /// The `CALL` op this frame replaces, restored if the frame is pruned.
    fallback: Option<IStateUpdateTypes::Call>,
    /// The caller uses what the `CALL` returned, so a restored `fallback` pins it.
    fallback_used: bool,
    dropped: bool,
    native_gas: u64,
    /// Gas of the storage writes and logs the program reproduces.
    effect_gas: u64,
    /// Native gas of calls and creates made from this frame, nested or not.
    child_call_gas: u64,
    /// The part of `child_call_gas` spent in stateless reads, which a program resolved against
    /// the traced state pins by code instead of running.
    stateless_read_gas: u64,
    /// The part of `stateless_read_gas` spent in reads that repeat a kept twin, which settlement
    /// runs once (see `dedupe_checks`).
    deduped_read_gas: u64,
    /// Native gas of the `CALL` ops in this frame's own program.
    direct_call_gas: u64,
    /// What `native_gas` and `direct_call_gas` spent inside the callees.
    native_callee_gas: u64,
    direct_callee_gas: u64,
    /// Native gas of the `CREATE`/`CREATE2` ops in this frame's own program.
    direct_create_gas: u64,
    /// Turned back into a `CALL` for not paying its nesting overhead.
    pruned: bool,
}

struct WalkFrame {
    depth: u64,
    storage_ctx: Option<Address>,
    /// The program this frame emits into; `None` for frames that replay natively.
    program: Option<usize>,
    /// Writes to every contract's storage made in this frame and committed by its
    /// children; merged into the parent on success, dropped on revert.
    journal: BTreeMap<Address, BTreeMap<B256, B256>>,
    out: Vec<StateUpdate>,
    /// Native gas of the `CALL` ops in `out`; travels with it, so a revert drops both.
    call_gas: u64,
    /// What `call_gas` spent inside the callees.
    callee_gas: u64,
    /// Native gas of the `CREATE`/`CREATE2` ops in `out`, travelling with it like `call_gas`.
    create_gas: u64,
    /// The gas at this frame's first step, and the `gasCost` of the `CALL` that opened it.
    entry_gas: u64,
    call_gas_cost: u64,
    emitted_view: BTreeMap<B256, B256>,
    emitted_call_gas: Option<u64>,
    /// `emitted_call_gas` measures a `CREATE`/`CREATE2` rather than a `CALL`.
    emitted_create: bool,
    /// Set on the first frame of a nested program: gas at the `CALL` that opened it.
    nested_start_gas: Option<u64>,
    /// Programs with this id or above were opened inside this frame, and are dropped with
    /// it if it reverts.
    first_program: usize,
    /// The op in the caller's output this frame's outcome pins.
    pin: Option<Await>,
    /// Inside a read of the program's own contract that runs as part of the program, where a
    /// `CALL` is checked as a read (see `call_check`).
    in_static: bool,
}

struct PendingFrame {
    parent_depth: u64,
    storage_ctx: Option<Address>,
    program: Option<usize>,
    emitted_view: BTreeMap<B256, B256>,
    emitted_call_gas: Option<u64>,
    emitted_create: bool,
    nested_start_gas: Option<u64>,
    call_gas_cost: u64,
    /// The op in the caller's output the call's outcome pins.
    pin: Option<Await>,
    in_static: bool,
}

/// The canonical storage image of `target` visible right now: every open frame's journal
/// for it, merged bottom-up.
fn visible_image(frames: &[WalkFrame], target: Address) -> BTreeMap<B256, B256> {
    let mut image = BTreeMap::new();
    for f in frames {
        if let Some(slots) = f.journal.get(&target) {
            for (slot, value) in slots {
                image.insert(*slot, *value);
            }
        }
    }
    image
}

/// Emit a canonical state slice for the program the top frame emits into.
fn flush_slice(frames: &mut [WalkFrame], programs: &[ProgramState]) {
    let cur = frames.last().expect("root frame must remain");
    let target = programs[cur.program.expect("only emitting frames flush")].target;
    let visible = visible_image(frames, target);
    let cur = frames.last_mut().expect("root frame must remain");
    for (slot, value) in visible {
        if cur.emitted_view.get(&slot) != Some(&value) {
            cur.out
                .push(StateUpdate::Store(IStateUpdateTypes::Store { slot, value }));
            cur.emitted_view.insert(slot, value);
        }
    }
}

/// Forget what each open frame emitted for slots another program's frame, or natively replayed
/// code, has since written: on-chain those slots now hold that frame's values, so the next
/// flush must re-assert them even where the trace shows them back at the emitted value.
fn forget_overwritten(
    frames: &mut [WalkFrame],
    programs: &[ProgramState],
    journal: &BTreeMap<Address, BTreeMap<B256, B256>>,
) {
    for f in frames {
        let Some(slots) = f.program.and_then(|p| journal.get(&programs[p].target)) else {
            continue;
        };
        for slot in slots.keys() {
            f.emitted_view.remove(slot);
        }
    }
}

/// Split a trace into per-frame programs with canonical state checkpointing.
///
/// The root frame's program is exactly what [`crate::compute_state_updates_canonical`]
/// produces when no callee is nested. A `CALL` from an emitting frame into a callee becomes a
/// `NESTED` op when the callee passes the trace-side eligibility rule (see
/// [`scan_candidates`]), `is_nestable(callee)` holds, and nesting it is cheaper under `cost`.
/// Every condition depends only on the trace and on `is_nestable`, which callers must answer
/// from state at the traced block so every prover splits the trace the same way.
///
/// Nesting is priced as if every stateless read is pinned by its code, so callers resolve the
/// frames' code markers ([`crate::observe::resolve_code_sizes`]) against the traced state. A
/// caller that will check reads by running them instead must split with
/// [`compute_frame_tree_canonical_running_reads`], or frames nest for gas they then spend.
///
/// Each nested frame's program gets its own slices: before every boundary (`CALL`, `CREATE`,
/// `NESTED`) its target is brought to the canonical image, and a final slice re-asserts every
/// slot the target's image holds when the frame returns. A callee that reverts natively yields
/// no frame and no `NESTED` op.
pub fn compute_frame_tree_canonical(
    trace: DefaultFrame,
    root: Address,
    is_nestable: &dyn Fn(Address) -> bool,
    cost: &NestingCostModel,
) -> Result<FrameTreeExtract> {
    split_frame_tree(trace, root, Eligibility::Consumers(is_nestable), cost, true)
}

/// [`compute_frame_tree_canonical`] for a call whose stateless reads can't be pinned by code: one
/// carrying EIP-7702 authorizations, which change code before it runs. Every read is checked by
/// running it, and nesting is priced that way, so a frame never nests for a read it then runs.
pub fn compute_frame_tree_canonical_running_reads(
    trace: DefaultFrame,
    root: Address,
    is_nestable: &dyn Fn(Address) -> bool,
    cost: &NestingCostModel,
) -> Result<FrameTreeExtract> {
    let mut tree = split_frame_tree(
        trace,
        root,
        Eligibility::Consumers(is_nestable),
        cost,
        false,
    )?;
    for frame in &mut tree.frames {
        crate::observe::unpin_stateless_reads(&mut frame.updates)?;
    }
    Ok(tree)
}

/// [`compute_frame_tree_canonical`] for code that never integrated the SDK: what a historical
/// transaction would have settled as had `root` and every contract in `owned` been consumers.
///
/// Any `CALL` from a frame into a contract in `owned` may become a frame, since these
/// contracts have no transition counter whose increment the rule could look for. Frames are
/// still kept only where nesting is cheaper under `cost`, and a callee using an op a program
/// cannot express stays a `CALL`. A contract in `owned` that is reached only through a contract
/// outside it runs inside that contract's native `CALL`, as it would in a real settlement.
/// Frames carry their counter's index where the trace shows one, and zero otherwise; the split
/// is for pricing, not for signing.
///
/// A historical transaction ran after others in its block, so no caller can fetch the code it
/// ran: every stateless read is checked by running it again (see
/// [`crate::observe::unpin_stateless_reads`]).
pub fn compute_frame_tree_hypothetical(
    trace: DefaultFrame,
    root: Address,
    owned: &BTreeSet<Address>,
    cost: &NestingCostModel,
) -> Result<FrameTreeExtract> {
    let mut tree = split_frame_tree(trace, root, Eligibility::Hypothetical(owned), cost, false)?;
    for frame in &mut tree.frames {
        crate::observe::unpin_stateless_reads(&mut frame.updates)?;
    }
    Ok(tree)
}

/// A program without its `NESTED` ops, for pricers that cannot execute them.
pub fn without_nested_ops(updates: &[StateUpdate]) -> Vec<StateUpdate> {
    updates
        .iter()
        .filter(|u| !matches!(u, StateUpdate::Nested(_)))
        .cloned()
        .collect()
}

/// The tree in one transaction: the root's gas, plus every child's less the base transaction cost
/// it was measured with, plus the nesting overhead of each child.
pub fn frame_tree_total(frame_gas: &[u64], cost: &NestingCostModel) -> u64 {
    frame_gas.iter().enumerate().fold(0u64, |total, (i, &gas)| {
        total.saturating_add(if i == 0 {
            gas
        } else {
            gas.saturating_sub(BASE_TX_COST)
                .saturating_add(cost.frame_overhead_gas)
        })
    })
}

/// Why a contract in a hypothetical split's owned set got no frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotNestedReason {
    /// A frame calls it, but the split kept that call a `CALL`.
    KeptAsCall,
    /// No frame calls it: it ran inside a native `CALL`, or not at all.
    NotReached,
}

impl NotNestedReason {
    pub fn describe(self) -> &'static str {
        match self {
            Self::KeptAsCall => {
                "called directly, but cheaper as a plain CALL (or it reverted, or uses transient \
                 storage or selfdestruct)"
            }
            Self::NotReached => {
                "not called from a nested frame: its caller is outside the owned set or was \
                 itself kept as a CALL, so it ran inside that call"
            }
        }
    }
}

/// Each contract in `owned` that [`compute_frame_tree_hypothetical`] gave no frame, and why.
pub fn unnested_owned(
    owned: &BTreeSet<Address>,
    frames: &[FrameProgram],
) -> Vec<(Address, NotNestedReason)> {
    let framed: BTreeSet<Address> = frames.iter().map(|f| f.target).collect();
    let called: BTreeSet<Address> = frames
        .iter()
        .flat_map(|f| &f.updates)
        .filter_map(|u| match u {
            StateUpdate::Call(call) => Some(call.target),
            _ => None,
        })
        .collect();
    owned
        .iter()
        .filter(|a| !framed.contains(*a))
        .map(|a| {
            let reason = if called.contains(a) {
                NotNestedReason::KeptAsCall
            } else {
                NotNestedReason::NotReached
            };
            (*a, reason)
        })
        .collect()
}

/// Which callees a split may turn into frames.
#[derive(Clone, Copy)]
enum Eligibility<'a> {
    /// Deployed consumers: `is_nestable`, and the callee's first effect is its counter increment.
    Consumers(&'a dyn Fn(Address) -> bool),
    /// Contracts priced as if they were consumers.
    Hypothetical(&'a BTreeSet<Address>),
}

impl Eligibility<'_> {
    /// The transition index the callee's frame takes, or `None` when the call stays a `CALL`.
    fn frame_index(self, candidate: Option<&Candidate>, callee: Option<Address>) -> Option<U256> {
        let candidate = candidate.filter(|c| !c.unsupported_op)?;
        let callee = callee?;
        match (self, candidate.bump) {
            (Self::Consumers(is_nestable), Bump::First(index)) if is_nestable(callee) => {
                Some(index)
            }
            (Self::Hypothetical(owned), bump) if owned.contains(&callee) => Some(match bump {
                Bump::First(index) => index,
                Bump::Undecided | Bump::Disqualified => U256::ZERO,
            }),
            _ => None,
        }
    }
}

#[tracing::instrument(name = "gas.trace_parse_frame_tree", skip_all, fields(frame_count = tracing::field::Empty))]
fn split_frame_tree(
    trace: DefaultFrame,
    root: Address,
    eligibility: Eligibility<'_>,
    cost: &NestingCostModel,
    reads_pinned: bool,
) -> Result<FrameTreeExtract> {
    let (candidates, root_index) = scan_candidates(&trace.struct_logs, root)?;
    let mut skipped_opcodes = HashSet::new();

    let mut programs = vec![ProgramState {
        target: root,
        caller: Address::ZERO,
        value: U256::ZERO,
        calldata_hash: B256::ZERO,
        transition_index: root_index,
        parent: None,
        updates: None,
        children: Vec::new(),
        fallback: None,
        fallback_used: false,
        dropped: false,
        native_gas: 0,
        effect_gas: 0,
        child_call_gas: 0,
        stateless_read_gas: 0,
        deduped_read_gas: 0,
        direct_call_gas: 0,
        native_callee_gas: 0,
        direct_callee_gas: 0,
        direct_create_gas: 0,
        pruned: false,
    }];
    let mut frames = vec![WalkFrame {
        depth: 1,
        storage_ctx: Some(root),
        program: Some(0),
        journal: BTreeMap::new(),
        out: Vec::new(),
        call_gas: 0,
        callee_gas: 0,
        create_gas: 0,
        entry_gas: 0,
        call_gas_cost: 0,
        emitted_view: BTreeMap::new(),
        emitted_call_gas: None,
        emitted_create: false,
        nested_start_gas: None,
        first_program: 0,
        pin: None,
        in_static: false,
    }];
    let mut pending: Option<PendingFrame> = None;
    let mut exits = ExitData::default();
    let mut pending_read: Option<(u64, PendingRead)> = None;
    let mut deployments = Deployments::default();
    // Which observations each program's effects depend on; the rest stay unpinned. Of the reads
    // that are, those whose callee ran stateless code are pinned by that code.
    let usage = Usage::of(&trace.struct_logs);
    let stateless = StatelessReads::of_used(&trace.struct_logs, &usage);
    let inlined_reads = self_reads(&trace.struct_logs, root);

    for (log_index, struct_log) in trace.struct_logs.into_iter().enumerate() {
        let depth = struct_log.depth;
        let op = struct_log.op.as_ref().to_string();

        exits.step(&struct_log)?;
        deployments.step(&struct_log);
        if let Some((read_depth, read)) = pending_read.take()
            && depth == read_depth
            && let Some(check) = read.check_from(&struct_log)
        {
            frames
                .last_mut()
                .expect("root frame must remain")
                .out
                .push(check);
        }

        if let Some(p) = pending.take() {
            if depth == p.parent_depth + 1 {
                let first_program = match (p.nested_start_gas, p.program) {
                    (Some(_), Some(id)) => id,
                    _ => programs.len(),
                };
                frames.push(WalkFrame {
                    depth,
                    storage_ctx: p.storage_ctx,
                    program: p.program,
                    journal: BTreeMap::new(),
                    out: Vec::new(),
                    call_gas: 0,
                    callee_gas: 0,
                    create_gas: 0,
                    entry_gas: struct_log.gas,
                    call_gas_cost: p.call_gas_cost,
                    emitted_view: p.emitted_view,
                    emitted_call_gas: p.emitted_call_gas,
                    emitted_create: p.emitted_create,
                    nested_start_gas: p.nested_start_gas,
                    first_program,
                    pin: p.pin,
                    in_static: p.in_static,
                });
            } else {
                if p.nested_start_gas.is_some() {
                    bail!(
                        "a nested candidate at depth {} opened no frame",
                        p.parent_depth
                    );
                }
                // No frame was entered (EOA / precompile / failed call): the call completed
                // inline, returning nothing. Pin it, and account its gas if it was emitted.
                if let Some(pin) = p.pin
                    && let Some(top) = stack_top(&struct_log, 0)
                {
                    let caller = frames.last_mut().expect("root frame must remain");
                    pin.resolve(&mut caller.out, top, &[])?;
                }
                if p.emitted_create {
                    let deployed = struct_log.stack.as_ref().and_then(|s| s.last());
                    if deployed.is_none_or(|address| address.is_zero()) {
                        bail!(failed_create(p.parent_depth));
                    }
                }
                if let Some(gas_after_opcode) = p.emitted_call_gas {
                    let gas = gas_after_opcode.saturating_sub(struct_log.gas);
                    let caller = frames.last_mut().expect("root frame must remain");
                    if p.emitted_create {
                        caller.create_gas += gas;
                    } else {
                        caller.call_gas += gas;
                    }
                    if let Some(parent) = caller.program {
                        programs[parent].child_call_gas += gas;
                    }
                }
            }
        }

        // Pop frames we have stepped out of. The resume log (this one) carries the child's
        // success flag on top of the parent's stack.
        while frames.last().map(|f| f.depth).unwrap_or(1) > depth {
            let closing_depth = frames.last().expect("frame stack underflow").depth;
            if closing_depth != depth + 1 {
                bail!(
                    "trace depth jumped from {closing_depth} to {depth} without resume logs — cannot attribute frame outcomes"
                );
            }
            let stack = struct_log
                .stack
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("resume log at depth {depth} has no stack"))?;
            let success = stack
                .last()
                .map(|v| !v.is_zero())
                .ok_or_else(|| anyhow::anyhow!("resume log at depth {depth} has empty stack"))?;

            let nested_root = frames.last().and_then(|f| f.nested_start_gas);
            if success && nested_root.is_some() {
                flush_slice(&mut frames, &programs);
            }
            let frame = frames.pop().expect("frame stack underflow");
            if frame.emitted_create && !success {
                bail!(failed_create(depth));
            }
            let read = match frame.pin {
                Some(Await::Static {
                    index,
                    stateless: true,
                }) => Some(index),
                _ => None,
            };
            if let Some(pin) = frame.pin {
                let top = *stack.last().expect("checked above");
                let returndata = exits.take(closing_depth);
                let caller = frames.last_mut().expect("root frame must remain");
                pin.resolve(&mut caller.out, top, &returndata)?;
            }
            let parent_program = frames.last().and_then(|f| f.program);
            if !success {
                for program in &mut programs[frame.first_program..] {
                    program.dropped = true;
                }
            }

            if let Some(gas_after_opcode) = frame.emitted_call_gas {
                let gas = gas_after_opcode.saturating_sub(struct_log.gas);
                let caller = frames.last_mut().expect("root frame must remain");
                if frame.emitted_create {
                    caller.create_gas += gas;
                } else {
                    caller.call_gas += gas;
                    caller.callee_gas +=
                        callee_gas(gas, frame.call_gas_cost, Some(frame.entry_gas));
                    if let Some(index) = read {
                        charge_stateless_read(&mut caller.out, index, gas);
                    }
                }
                if let Some(parent) = parent_program {
                    programs[parent].child_call_gas += gas;
                    if read.is_some() {
                        programs[parent].stateless_read_gas += gas;
                    }
                }
            }

            if let Some(start_gas) = nested_root {
                let id = frame.program.expect("a nested frame emits");
                // If pruning turns the frame back into a `CALL`, that `CALL` is pinned like any
                // other.
                let returndata = exits.take(closing_depth);
                let fallback_used = programs[id].fallback_used;
                if let Some(fallback) = programs[id].fallback.as_mut()
                    && (fallback_used || !success)
                {
                    fallback.resultHash = call_pin(success, !fallback.value.is_zero(), &returndata);
                }
                if success {
                    let native = start_gas.saturating_sub(struct_log.gas);
                    programs[id].native_gas = native;
                    programs[id].native_callee_gas =
                        callee_gas(native, frame.call_gas_cost, Some(frame.entry_gas));
                    programs[id].updates = Some(frame.out);
                    programs[id].direct_call_gas = frame.call_gas;
                    programs[id].direct_callee_gas = frame.callee_gas;
                    programs[id].direct_create_gas = frame.create_gas;
                    if let Some(parent) = parent_program {
                        programs[parent].child_call_gas += native;
                    }
                    forget_overwritten(&mut frames, &programs, &frame.journal);
                    let parent = frames.last_mut().expect("root frame must remain");
                    for (addr, slots) in frame.journal {
                        parent.journal.entry(addr).or_default().extend(slots);
                    }
                } else {
                    // The callee reverted and its caller carried on: there is nothing to apply,
                    // so the op goes too.
                    let parent = frames.last_mut().expect("root frame must remain");
                    match parent.out.pop() {
                        Some(StateUpdate::Nested(_)) => {}
                        other => {
                            bail!("reverted nested frame's op was not the parent's last: {other:?}")
                        }
                    }
                }
                continue;
            }

            if success {
                let child_emitting = frame.program.is_some();
                // An emitting child here shares its parent's program, so its writes are that
                // program's own.
                if !child_emitting {
                    forget_overwritten(&mut frames, &programs, &frame.journal);
                }
                let parent = frames.last_mut().expect("root frame must remain");
                for (addr, slots) in frame.journal {
                    parent.journal.entry(addr).or_default().extend(slots);
                }
                parent.out.extend(frame.out);
                parent.call_gas += frame.call_gas;
                parent.callee_gas += frame.callee_gas;
                parent.create_gas += frame.create_gas;
                // An emitting child ran while the parent was suspended, so its emitted view
                // is a superset of the parent's — adopt it.
                if child_emitting {
                    parent.emitted_view = frame.emitted_view;
                }
            }
            // On failure everything (journal, out, view) is dropped — the EVM rolled the
            // whole sub-frame back.
        }

        let idx = frames.len() - 1;
        let cur_program = frames[idx].program;
        let cur_emitting = cur_program.is_some();
        let cur_ctx = frames[idx].storage_ctx;
        let op_errored = struct_log.error.is_some();

        if cur_emitting
            && !op_errored
            && usage.used(log_index)
            && let Some(read) = PendingRead::of(&struct_log, cur_ctx)
            && !deployments.read_by(&read)
        {
            pending_read = Some((depth, read));
        }

        match op.as_str() {
            "SSTORE" => {
                if let Some(ctx) = cur_ctx
                    && !op_errored
                {
                    let mut stack = struct_log
                        .stack
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("SSTORE log has no stack"))?;
                    stack.reverse();
                    let slot: B256 = stack[0].into();
                    let value: B256 = stack[1].into();
                    frames[idx]
                        .journal
                        .entry(ctx)
                        .or_default()
                        .insert(slot, value);
                    if let Some(p) = cur_program
                        && programs[p].target == ctx
                    {
                        programs[p].effect_gas += struct_log.gas_cost;
                    }
                }
            }
            "TSTORE" | "SELFDESTRUCT" => {
                if cur_emitting {
                    skipped_opcodes.insert(op.clone());
                }
            }
            "DELEGATECALL" | "CALLCODE" => {
                if !op_errored {
                    let emitted_view = if cur_emitting {
                        frames[idx].emitted_view.clone()
                    } else {
                        BTreeMap::new()
                    };
                    pending = Some(PendingFrame {
                        parent_depth: depth,
                        storage_ctx: cur_ctx,
                        program: cur_program,
                        emitted_view,
                        emitted_call_gas: None,
                        emitted_create: false,
                        nested_start_gas: None,
                        call_gas_cost: 0,
                        pin: None,
                        in_static: frames[idx].in_static,
                    });
                }
            }
            "STATICCALL" => {
                if !op_errored {
                    let stack = struct_log
                        .stack
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("STATICCALL log has no stack"))?;
                    let callee = stack
                        .get(stack.len().wrapping_sub(2))
                        .map(|v| Address::from_word((*v).into()));
                    // A used read of the program's own contract runs as part of the program, as
                    // a `DELEGATECALL` would: its own-storage reads are the frame's computation,
                    // and what it reads outside is pinned inside it (see `self_reads`).
                    if let Some(program) = cur_program
                        && callee == Some(programs[program].target)
                        && usage.used(log_index)
                        && inlined_reads.contains(&log_index)
                    {
                        pending = Some(PendingFrame {
                            parent_depth: depth,
                            storage_ctx: callee,
                            program: cur_program,
                            emitted_view: frames[idx].emitted_view.clone(),
                            emitted_call_gas: None,
                            emitted_create: false,
                            nested_start_gas: None,
                            call_gas_cost: 0,
                            pin: None,
                            in_static: true,
                        });
                        continue;
                    }
                    // A read an emitting frame makes and uses is pinned where it happens. Its
                    // callee runs code, which can read the target, so the target's storage is
                    // brought to the canonical image first, as at a `CALL`.
                    let mut pin = None;
                    if cur_emitting
                        && usage.used(log_index)
                        && let Some(check) = static_check(&struct_log)?
                    {
                        flush_slice(&mut frames, &programs);
                        frames[idx].out.push(check);
                        let index = frames[idx].out.len() - 1;
                        // A read of stateless code may be pinned by that code instead: its
                        // markers follow the check until a caller resolves one or the other.
                        let code = stateless.code_of(log_index);
                        if let Some(accounts) = code {
                            frames[idx]
                                .out
                                .extend(accounts.iter().map(|&account| code_check(account)));
                        }
                        pin = Some(Await::Static {
                            index,
                            stateless: code.is_some(),
                        });
                    }
                    // Settlement runs a checked read again, so its gas counts like a `CALL`'s;
                    // a stateless read's too, which may fall back to that.
                    let checked = pin.is_some();
                    pending = Some(PendingFrame {
                        parent_depth: depth,
                        storage_ctx: callee,
                        program: None,
                        emitted_view: BTreeMap::new(),
                        emitted_call_gas: checked.then_some(struct_log.gas),
                        emitted_create: false,
                        nested_start_gas: None,
                        call_gas_cost: if checked { struct_log.gas_cost } else { 0 },
                        pin,
                        in_static: false,
                    });
                }
            }
            "CALL" => {
                let stack = struct_log
                    .stack
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("CALL log has no stack"))?;
                let callee = stack
                    .get(stack.len().wrapping_sub(2))
                    .map(|v| Address::from_word((*v).into()));
                // In a read of the program's own contract the call is static: checked as a read,
                // whatever the program does with its result, since settlement doesn't run it as
                // a call that would have to succeed.
                if cur_emitting && frames[idx].in_static {
                    if !op_errored {
                        let mut pin = None;
                        if let Some(check) = call_check(&struct_log)? {
                            flush_slice(&mut frames, &programs);
                            frames[idx].out.push(check);
                            pin = Some(Await::Static {
                                index: frames[idx].out.len() - 1,
                                stateless: false,
                            });
                        }
                        let checked = pin.is_some();
                        pending = Some(PendingFrame {
                            parent_depth: depth,
                            storage_ctx: callee,
                            program: None,
                            emitted_view: BTreeMap::new(),
                            emitted_call_gas: checked.then_some(struct_log.gas),
                            emitted_create: false,
                            nested_start_gas: None,
                            call_gas_cost: if checked { struct_log.gas_cost } else { 0 },
                            pin,
                            in_static: false,
                        });
                    }
                    continue;
                }
                let gas_after_opcode = struct_log.gas;
                let mut next = PendingFrame {
                    parent_depth: depth,
                    storage_ctx: callee,
                    program: None,
                    emitted_view: BTreeMap::new(),
                    emitted_call_gas: None,
                    emitted_create: false,
                    nested_start_gas: None,
                    call_gas_cost: struct_log.gas_cost,
                    pin: None,
                    in_static: false,
                };
                if cur_emitting && !op_errored {
                    // Boundary: external code is about to observe the current target's
                    // storage — bring it to the canonical image first.
                    flush_slice(&mut frames, &programs);
                    let nested_index = eligibility.frame_index(candidates.get(&log_index), callee);
                    let mut decoded = Vec::with_capacity(1);
                    if append_state_update_from_struct_log(&mut decoded, struct_log)?.is_some() {
                        unreachable!("CALL is never a skipped opcode");
                    }
                    match (nested_index, decoded.pop()) {
                        (Some(index), Some(StateUpdate::Call(call))) => {
                            let parent = cur_program.expect("emitting");
                            let id = programs.len();
                            programs.push(ProgramState {
                                target: call.target,
                                caller: cur_ctx.unwrap_or_default(),
                                value: call.value,
                                calldata_hash: keccak256(&call.callargs),
                                transition_index: Some(index),
                                parent: Some(parent),
                                updates: None,
                                children: Vec::new(),
                                fallback: Some(call.clone()),
                                fallback_used: usage.used(log_index),
                                dropped: false,
                                native_gas: 0,
                                effect_gas: 0,
                                child_call_gas: 0,
                                stateless_read_gas: 0,
                                deduped_read_gas: 0,
                                direct_call_gas: 0,
                                native_callee_gas: 0,
                                direct_callee_gas: 0,
                                direct_create_gas: 0,
                                pruned: false,
                            });
                            programs[parent].children.push(id);
                            frames[idx]
                                .out
                                .push(StateUpdate::Nested(IStateUpdateTypes::Nested {
                                    target: call.target,
                                    value: call.value,
                                    childLeaf: B256::ZERO,
                                }));
                            next.program = Some(id);
                            next.nested_start_gas = Some(gas_after_opcode);
                        }
                        (_, Some(update)) => {
                            if let StateUpdate::Call(call) = &update
                                && !is_precompile(call.target)
                            {
                                next.pin = Some(Await::Call {
                                    index: frames[idx].out.len(),
                                    value_sent: !call.value.is_zero(),
                                    used: usage.used(log_index),
                                });
                            }
                            frames[idx].out.push(update);
                            next.emitted_call_gas = Some(gas_after_opcode);
                        }
                        (_, None) => bail!("CALL produced no update"),
                    }
                }
                if !op_errored {
                    pending = Some(next);
                }
            }
            "CREATE" | "CREATE2" => {
                let emitted = cur_emitting && !op_errored;
                let gas_at_opcode = struct_log.gas;
                if emitted {
                    // Initcode can call back into the target: boundary here too.
                    flush_slice(&mut frames, &programs);
                    if append_state_update_from_struct_log(&mut frames[idx].out, struct_log)?
                        .is_some()
                    {
                        unreachable!("CREATE/CREATE2 are never skipped opcodes");
                    }
                }
                // A `CREATE`'s address depends on the deployer's nonce, so it is pinned. Indexed
                // after the flush, which can put the target's pending STOREs ahead of it.
                let pin =
                    (emitted && op == "CREATE" && usage.used(log_index)).then(|| Await::Create {
                        index: frames[idx].out.len() - 1,
                    });
                if !op_errored {
                    pending = Some(PendingFrame {
                        parent_depth: depth,
                        // A fresh deployment can never alias a target (targets already have
                        // code), so its writes are never emitted.
                        storage_ctx: None,
                        program: None,
                        emitted_view: BTreeMap::new(),
                        // The op re-runs its initcode on replay, so its native gas is paid
                        // on-chain just like an emitted `CALL`'s.
                        emitted_call_gas: emitted.then_some(gas_at_opcode),
                        emitted_create: emitted,
                        nested_start_gas: None,
                        call_gas_cost: 0,
                        pin,
                        in_static: false,
                    });
                }
            }
            "LOG0" | "LOG1" | "LOG2" | "LOG3" | "LOG4" if cur_emitting && !op_errored => {
                let gas_cost = struct_log.gas_cost;
                let skipped =
                    append_state_update_from_struct_log(&mut frames[idx].out, struct_log)?;
                debug_assert!(skipped.is_none(), "LOG* is never a skipped opcode");
                programs[cur_program.expect("emitting")].effect_gas += gas_cost;
            }
            _ => {}
        }
    }

    if frames.len() != 1 {
        bail!(
            "trace ended with {} unclosed frame(s) — malformed trace",
            frames.len() - 1
        );
    }

    // Final slice: the signed program must fully determine the root target's end state,
    // even if a re-entrant call's on-chain replay diverged.
    flush_slice(&mut frames, &programs);
    let root_frame = frames.pop().expect("root frame present");
    programs[0].updates = Some(root_frame.out);
    for program in &mut programs {
        if let Some(updates) = program.updates.as_mut() {
            program.deduped_read_gas = dedupe_checks(updates);
        }
    }
    programs[0].direct_call_gas = root_frame.call_gas;
    programs[0].direct_callee_gas = root_frame.callee_gas;
    programs[0].direct_create_gas = root_frame.create_gas;

    let counter_moves = root_frame
        .journal
        .iter()
        .filter(|(_, slots)| slots.contains_key(&STATE_TRACKER_SLOT))
        .map(|(addr, _)| *addr)
        .collect();

    drop_descendants_of_dropped(&mut programs);
    let dropped: Vec<bool> = programs.iter().map(|p| p.dropped).collect();
    for program in &mut programs {
        program.children.retain(|c| !dropped[*c]);
    }
    prune_unprofitable(&mut programs, cost, reads_pinned);
    let call_gas_total = native_call_gas(&programs, |p| (p.direct_call_gas, p.native_gas));
    let callee_gas_total =
        native_call_gas(&programs, |p| (p.direct_callee_gas, p.native_callee_gas));
    // A pruned frame's creates are already inside its native gas in `call_gas_total`.
    let create_gas_total = native_call_gas(&programs, |p| (p.direct_create_gas, 0));
    let frames = compact(programs)?;
    tracing::Span::current().record("frame_count", frames.len());

    Ok(FrameTreeExtract {
        frames,
        skipped_opcodes,
        call_gas_total,
        callee_gas_total,
        create_gas_total,
        counter_moves,
    })
}

/// `updates` as a program settles. With `reads_pinned`, each stateless read keeps its code
/// markers, which become code checks, and drops the `STATICCALL_CHECK` they replace; an
/// account's code is checked once however many reads ran it. Otherwise each read keeps its
/// check and drops its markers.
fn settled_program(updates: &[StateUpdate], reads_pinned: bool) -> Vec<StateUpdate> {
    let marker = |i: usize| updates.get(i).is_some_and(crate::observe::is_code_marker);
    let mut checked = HashSet::new();
    updates
        .iter()
        .enumerate()
        .filter(|(i, update)| match update {
            StateUpdate::StaticCallCheck(_) if reads_pinned => !marker(i + 1),
            StateUpdate::CodehashCheck(code) if marker(*i) => {
                reads_pinned && checked.insert(code.account)
            }
            _ => true,
        })
        .map(|(_, update)| update.clone())
        .collect()
}

/// Pre-order puts every parent before its children, so one forward pass reaches a whole
/// subtree.
fn drop_descendants_of_dropped(programs: &mut [ProgramState]) {
    for id in 1..programs.len() {
        if let Some(parent) = programs[id].parent
            && programs[parent].dropped
        {
            programs[id].dropped = true;
        }
    }
}

fn depth_of(programs: &[ProgramState], mut id: usize) -> u64 {
    let mut depth = 0;
    while let Some(parent) = programs[id].parent {
        depth += 1;
        id = parent;
    }
    depth
}

/// Turns back into a `CALL` every nested frame that does not pay for its nesting overhead,
/// children first so a parent's witness is sized with only the children that stay nested.
///
/// A frame's benefit is its own computation plus the net savings of the children it keeps
/// nested, because turning a frame back into a `CALL` runs its whole subtree natively. A cheap
/// frame in front of an expensive one therefore stays nested when the pair pays for itself.
///
/// With `reads_pinned`, the frame's stateless reads count as computation it saves: its program
/// pins them by code, where its native `CALL` would run them. A read that can't be pinned after
/// all (an EIP-7702 account, say) then runs in the frame too, which costs at most the overhead.
fn prune_unprofitable(programs: &mut [ProgramState], cost: &NestingCostModel, reads_pinned: bool) {
    let mut witness_bytes = vec![0usize; programs.len()];
    let mut net_savings = vec![0u64; programs.len()];
    for id in (1..programs.len()).rev() {
        if programs[id].dropped {
            continue;
        }
        // Sized as the program settles: each stateless read either pinned by its code markers
        // or checked by running it, never both.
        let program = settled_program(
            programs[id].updates.as_deref().unwrap_or_default(),
            reads_pinned,
        );
        let code_checks = program
            .iter()
            .filter(|update| crate::observe::is_code_marker(update))
            .count() as u64;
        let program_bytes = encoded_program(&program).len();
        let children_bytes: usize = programs[id]
            .children
            .iter()
            .map(|c| witness_bytes[*c])
            .sum();
        witness_bytes[id] =
            WITNESS_HEAD_BYTES + program_bytes + ESTIMATED_PROOF_WORDS * 32 + children_bytes;

        let depth = depth_of(programs, id);
        let per_byte = cost.witness_byte_gas + depth * cost.witness_byte_gas_per_level;
        let overhead = cost
            .frame_overhead_gas
            .saturating_add((witness_bytes[id] as u64).saturating_mul(per_byte));
        // A pinned read isn't free: each account whose code it ran is checked instead.
        let reads_not_run = if reads_pinned {
            programs[id]
                .stateless_read_gas
                .saturating_sub(code_checks.saturating_mul(COLD_ACCOUNT_ACCESS_COST))
        } else {
            // Checked by running them, a read and its repeat run once between them.
            programs[id].deduped_read_gas
        };
        let calls_run = programs[id].child_call_gas.saturating_sub(reads_not_run);
        let computation = programs[id]
            .native_gas
            .saturating_sub(programs[id].effect_gas)
            .saturating_sub(calls_run);
        let children_savings: u64 = programs[id].children.iter().map(|c| net_savings[*c]).sum();
        let benefit = computation.saturating_add(children_savings);
        if benefit > overhead {
            net_savings[id] = benefit - overhead;
            continue;
        }

        let parent = programs[id].parent.expect("non-root frames have a parent");
        let position = programs[parent]
            .children
            .iter()
            .position(|c| *c == id)
            .expect("a kept frame is among its parent's children");
        let fallback = programs[id]
            .fallback
            .clone()
            .expect("nested frames keep their CALL");
        let updates = programs[parent]
            .updates
            .as_mut()
            .expect("a kept parent has a program");
        let op = updates
            .iter_mut()
            .filter(|u| matches!(u, StateUpdate::Nested(_)))
            .nth(position)
            .expect("one NESTED op per child");
        *op = StateUpdate::Call(fallback);
        programs[parent].children.remove(position);
        programs[id].dropped = true;
        programs[id].pruned = true;
        for d in (id + 1)..programs.len() {
            if let Some(p) = programs[d].parent
                && programs[p].dropped
            {
                programs[d].dropped = true;
            }
        }
    }
}

/// A replayed `Create`/`Create2` that fails reverts the whole settlement, and dropping the op
/// instead would skip the nonce bump the failed attempt made, moving every later `CREATE`.
pub(crate) fn failed_create(depth: u64) -> String {
    format!(
        "an emitted CREATE/CREATE2 at depth {depth} failed in the trace; its replay would revert \
         the settlement"
    )
}

/// Native gas of every `CALL` the kept programs replay: their own `CALL` ops, plus each pruned
/// frame whose parent is kept, which now runs as one call with its whole subtree inside.
/// `gas` picks a program's (direct, native) figures to sum.
fn native_call_gas(programs: &[ProgramState], gas: impl Fn(&ProgramState) -> (u64, u64)) -> u64 {
    programs
        .iter()
        .map(|p| {
            if !p.dropped {
                gas(p).0
            } else if p.pruned && p.parent.is_some_and(|parent| !programs[parent].dropped) {
                gas(p).1
            } else {
                0
            }
        })
        .sum()
}

fn compact(programs: Vec<ProgramState>) -> Result<Vec<FrameProgram>> {
    let mut remap = vec![usize::MAX; programs.len()];
    let mut next = 0;
    for (id, p) in programs.iter().enumerate() {
        if !p.dropped {
            remap[id] = next;
            next += 1;
        }
    }
    programs
        .into_iter()
        .filter(|p| !p.dropped)
        .map(|p| {
            Ok(FrameProgram {
                target: p.target,
                caller: p.caller,
                value: p.value,
                calldata_hash: p.calldata_hash,
                transition_index: p.transition_index,
                updates: p
                    .updates
                    .ok_or_else(|| anyhow::anyhow!("a kept frame never returned"))?,
                children: p.children.into_iter().map(|c| remap[c]).collect(),
            })
        })
        .collect()
}

// ============================================================================
// Encoding
// ============================================================================

/// A frame tree hashed, built and packaged for `verifyAndUpdateTree`.
#[derive(Debug, Clone)]
pub struct EncodedTree {
    pub root: B256,
    /// The expiry leaf followed by one leaf per frame.
    pub leaves: Vec<B256>,
    pub frame_leaves: Vec<B256>,
    pub programs: Vec<Bytes>,
    /// `abi.encode(Witness)` per frame; empty for the root, which takes its fields directly.
    pub witnesses: Vec<Bytes>,
    pub root_children: Vec<Bytes>,
    pub root_proof: Vec<B256>,
    pub expiry_proof: Vec<B256>,
    /// The `root_inputs_hash` bound into the root leaf: `TreeSubmission.inputsHash` must equal it.
    pub inputs_hash: B256,
}

/// The `targetFunction` a call with `calldata` is signed under: its first four bytes, or zero for
/// calldata shorter than four, exactly as `GasKillerSlasher.verifyInputs` derives it. Not the
/// EVM's `msg.sig`, which would zero-pad a short prefix.
pub fn root_selector(calldata: &[u8]) -> FixedBytes<4> {
    match calldata.get(..4) {
        Some(head) => FixedBytes::from_slice(head),
        None => FixedBytes::ZERO,
    }
}

/// Hash every frame bottom-up (a `NESTED` op names its child's leaf, and a leaf hashes its
/// program), build the tree, then build witnesses bottom-up (a witness carries its children's).
///
/// `root_value` is the `msg.value` the tree settles with. The trace can't supply it, which is why
/// the root frame's own `value` is always zero. `root_inputs_hash` is the root call's
/// [`inputs_hash`], which needs the anchor block's hash the trace doesn't carry either. It must
/// commit to the caller, anchor block and calldata the frames were traced from, and
/// `root_selector` must be that calldata's [`root_selector`]: signers are slashable for a tree whose
/// committed inputs don't reproduce it. evmsketch's `EncodedFrameTree::encode` passes both from
/// the trace. Zero inputs are rejected, as v0.3.0 settlement rejects them.
pub fn encode_frame_tree(
    frames: &[FrameProgram],
    root_selector: FixedBytes<4>,
    root_inputs_hash: B256,
    root_value: U256,
    chain_id: u64,
    expiry_block: u64,
) -> Result<EncodedTree> {
    let n = frames.len();
    if n == 0 {
        bail!("a frame tree needs a root frame");
    }
    if root_inputs_hash.is_zero() {
        bail!("a frame tree needs the root call's inputs hash; settlement rejects a zero one");
    }
    let mut frame_leaves = vec![B256::ZERO; n];
    let mut programs = vec![Bytes::new(); n];

    for i in (0..n).rev() {
        let frame = &frames[i];
        let mut updates = frame.updates.clone();
        let mut children = frame.children.iter();
        for update in updates.iter_mut() {
            if let StateUpdate::Nested(nested) = update {
                let child = *children.next().ok_or_else(|| {
                    anyhow::anyhow!("frame {i} has more NESTED ops than children")
                })?;
                if child <= i || child >= n {
                    bail!("frame {i} names child {child} outside pre-order");
                }
                nested.childLeaf = frame_leaves[child];
            }
        }
        if children.next().is_some() {
            bail!("frame {i} has more children than NESTED ops");
        }
        programs[i] = encoded_program(&updates);
        let index = frame
            .transition_index
            .ok_or_else(|| anyhow::anyhow!("frame {i} has no transition index"))?;
        frame_leaves[i] = if i == 0 {
            root_leaf(
                index,
                chain_id,
                frame.target,
                root_selector,
                root_inputs_hash,
                &programs[0],
                root_value,
            )
        } else {
            nested_leaf(
                chain_id,
                frame.target,
                index,
                frame.caller,
                frame.value,
                frame.calldata_hash,
                &programs[i],
            )
        };
    }

    let mut leaves = Vec::with_capacity(n + 1);
    leaves.push(expiry_leaf(chain_id, frames[0].target, expiry_block));
    leaves.extend_from_slice(&frame_leaves);
    let root = merkle_root(&leaves)?;

    let mut witnesses = vec![Bytes::new(); n];
    for i in (1..n).rev() {
        let witness = Witness {
            calldataHash: frames[i].calldata_hash,
            storageUpdates: programs[i].clone(),
            proof: merkle_proof(&leaves, i + 1)?,
            children: frames[i]
                .children
                .iter()
                .map(|c| witnesses[*c].clone())
                .collect(),
        };
        witnesses[i] = witness.abi_encode().into();
    }
    let root_children = frames[0]
        .children
        .iter()
        .map(|c| witnesses[*c].clone())
        .collect();

    Ok(EncodedTree {
        root,
        root_proof: merkle_proof(&leaves, 1)?,
        expiry_proof: merkle_proof(&leaves, 0)?,
        leaves,
        frame_leaves,
        programs,
        witnesses,
        root_children,
        inputs_hash: root_inputs_hash,
    })
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{address, b256, bytes};
    use alloy_sol_types::SolType;

    use super::*;
    use crate::observe::result_hash;
    use crate::trace::compute_state_updates_canonical;

    // ------------------------------------------------------------------------
    // Parity with solidity-sdk `test/NestedFramesParity.t.sol`
    // ------------------------------------------------------------------------

    const A11CE: Address = address!("0x00000000000000000000000000000000000a11ce");
    const B0B: Address = address!("0x0000000000000000000000000000000000000b0b");

    /// Against solidity-sdk v0.3.0's `NestedFrames.rootLeaf` at chain id 1.
    #[test]
    fn root_leaf_matches_solidity() {
        let leaf = |value| {
            root_leaf(
                U256::from(7),
                1,
                A11CE,
                FixedBytes::from([0x12, 0x34, 0x56, 0x78]),
                keccak256("inputs"),
                &bytes!("c0ffee"),
                value,
            )
        };
        assert_eq!(
            leaf(U256::ZERO),
            b256!("0x04fb7ada9fc6f403beaee982f0568744c66d954395a4c0f6bc8bb9a64f798145")
        );
        assert_eq!(
            leaf(U256::from(5)),
            b256!("0xef4f22b13bfad251e1fce7349f499c83377ed2b326e9903eab9d20b1f5fecfac")
        );
    }

    /// Against solidity-sdk v0.3.0's `TransitionDigest.inputsHash`.
    #[test]
    fn inputs_hash_matches_solidity() {
        assert_eq!(
            inputs_hash(
                B0B,
                1060,
                keccak256("block"),
                keccak256(bytes!("12345678c0ffee")),
                1 << 40,
                1 << 40,
                keccak256("auths"),
            ),
            b256!("0x5378a5944afef57917c4fe87b5a616fd97dd2c7c98fab9c6d3c297019765d4b5")
        );
    }

    /// Against `keccak256(abi.encode(authorizations))` as `cast` computes it.
    #[test]
    fn authorizations_hash_matches_solidity() {
        assert_eq!(authorizations_hash(&[]), B256::ZERO);
        let auth = Authorization {
            chainId: U256::from(1),
            delegate: address!("0x000000000000000000000000000000000000de1e"),
            nonce: 7,
            yParity: 1,
            r: U256::from(2),
            s: U256::from(3),
        };
        assert_eq!(
            authorizations_hash(&[auth]),
            b256!("0xfa775a0a1387e0312f12f87fab7774d9206856b4f546ce11ead1c99ea4549924")
        );
    }

    #[test]
    fn nested_leaf_matches_solidity() {
        assert_eq!(
            nested_leaf(
                1,
                A11CE,
                U256::from(3),
                B0B,
                U256::from(5),
                keccak256("cd"),
                &bytes!("c0ffee")
            ),
            b256!("0x6178b9fced3f51c19e98e4b19474afc92e8e93f80bcccedbb8e4beffaf750c4a")
        );
    }

    #[test]
    fn expiry_leaf_matches_solidity() {
        assert_eq!(
            expiry_leaf(1, A11CE, 1060),
            b256!("0x1ca6f6e91b62fff1e8c6ef2374f2b9288cc36775340d330769a2acf58854ebb2")
        );
    }

    #[test]
    fn tree_matches_solidity() {
        let leaves: Vec<B256> = (0..5u64)
            .map(|i| keccak256(("tree".to_string(), U256::from(i)).abi_encode_params()))
            .collect();
        assert_eq!(
            merkle_root(&leaves).unwrap(),
            b256!("0x03f33a58ce39118744da6fa898233d2b505f3de76e7f62224053edafe87ab482")
        );
        let proof: Vec<u8> = merkle_proof(&leaves, 3)
            .unwrap()
            .iter()
            .flat_map(|p| p.0)
            .collect();
        assert_eq!(
            keccak256(proof),
            b256!("0x569c3f0a5fe11b3463b7d547bd91b8d31c5dee3f1af947c028439fe893ba0dac")
        );
    }

    #[test]
    fn witness_encoding_matches_solidity() {
        let witness = Witness {
            calldataHash: keccak256("cd"),
            storageUpdates: bytes!("c0ffee"),
            proof: vec![keccak256("p0"), keccak256("p1")],
            children: vec![bytes!("beef")],
        };
        assert_eq!(
            keccak256(witness.abi_encode()),
            b256!("0x40ce15e5d0c20c9213984d208f78f17446a30c62c1184ac83a678320116d7f6e")
        );
    }

    #[test]
    fn every_leaf_verifies_and_odd_nodes_move_up() {
        for n in 1..=9usize {
            let leaves: Vec<B256> = (0..n as u64).map(|i| keccak256(i.to_be_bytes())).collect();
            let root = merkle_root(&leaves).unwrap();
            for (i, leaf) in leaves.iter().enumerate() {
                assert!(verify(&merkle_proof(&leaves, i).unwrap(), root, *leaf));
            }
        }
    }

    fn verify(proof: &[B256], root: B256, leaf: B256) -> bool {
        proof.iter().fold(leaf, |acc, p| hash_pair(acc, *p)) == root
    }

    // ------------------------------------------------------------------------
    // Frame tree extraction
    // ------------------------------------------------------------------------

    const ROOT: Address = Address::new([0x77; 20]);
    const B: Address = Address::new([0xbb; 20]);
    const C: Address = Address::new([0xcc; 20]);
    const LIB: Address = Address::new([0x11; 20]);

    fn word(a: Address) -> U256 {
        U256::from_be_slice(a.as_slice())
    }

    fn slot(n: u64) -> B256 {
        B256::from(U256::from(n))
    }

    fn log(op: &str, depth: u64, gas: u64, top_first: &[U256], gas_cost: u64) -> StructLog {
        let mut stack = top_first.to_vec();
        stack.reverse();
        StructLog {
            pc: 0,
            op: op.to_string().into(),
            gas,
            gas_cost,
            depth,
            error: None,
            stack: Some(stack),
            return_data: None,
            memory: Some(vec![]),
            memory_size: None,
            storage: None,
            refund_counter: None,
        }
    }

    fn sstore(depth: u64, s: B256, v: u64) -> StructLog {
        log("SSTORE", depth, 5_000_000, &[s.into(), U256::from(v)], 0)
    }

    fn bump(depth: u64, to: u64) -> StructLog {
        sstore(depth, STATE_TRACKER_SLOT, to)
    }

    fn call(depth: u64, gas: u64, callee: Address) -> StructLog {
        let args = [
            U256::from(gas),
            word(callee),
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
        ];
        log("CALL", depth, gas, &args, 0)
    }

    fn delegatecall(depth: u64, gas: u64, callee: Address) -> StructLog {
        let args = [
            U256::from(gas),
            word(callee),
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
        ];
        log("DELEGATECALL", depth, gas, &args, 0)
    }

    fn resume(depth: u64, gas: u64, success: bool) -> StructLog {
        log("JUMPDEST", depth, gas, &[U256::from(success as u64)], 0)
    }

    fn trace(logs: Vec<StructLog>) -> DefaultFrame {
        DefaultFrame {
            failed: false,
            gas: 0,
            return_value: Default::default(),
            struct_logs: logs,
        }
    }

    fn split(logs: Vec<StructLog>, nestable: &[Address]) -> FrameTreeExtract {
        let nestable = nestable.to_vec();
        compute_frame_tree_canonical(
            trace(logs),
            ROOT,
            &move |a| nestable.contains(&a),
            &NESTING_COST_MODEL_V1,
        )
        .expect("frame tree")
    }

    fn kinds(updates: &[StateUpdate]) -> Vec<&'static str> {
        updates
            .iter()
            .map(|u| match u {
                StateUpdate::Store(_) => "STORE",
                StateUpdate::Call(_) => "CALL",
                StateUpdate::Nested(_) => "NESTED",
                StateUpdate::Create(_) | StateUpdate::Create2(_) => "CREATE",
                _ => "LOG",
            })
            .collect()
    }

    fn stores(updates: &[StateUpdate]) -> Vec<(B256, B256)> {
        updates
            .iter()
            .filter_map(|u| match u {
                StateUpdate::Store(s) => Some((s.slot, s.value)),
                _ => None,
            })
            .collect()
    }

    /// The root bumps, writes slot 1, then calls `callee`, which bumps to `callee_index + 1`
    /// and writes slot 5. Native gas of the call is `call_gas - resume_gas`.
    fn root_calls(
        callee: Address,
        callee_index: u64,
        call_gas: u64,
        resume_gas: u64,
    ) -> Vec<StructLog> {
        vec![
            bump(1, 1),
            sstore(1, slot(1), 10),
            call(1, call_gas, callee),
            bump(2, callee_index + 1),
            sstore(2, slot(5), 50),
            resume(1, resume_gas, true),
        ]
    }

    // ── Observation pins (solidity-sdk v0.2.0) ──────────────────────────

    const DATA: u64 = 0x2a;

    /// A callee's `RETURN` or `REVERT` of one word holding [`DATA`].
    fn exit(op: &str, depth: u64) -> StructLog {
        let mut l = log(op, depth, 900_000, &[U256::ZERO, U256::from(32)], 0);
        l.memory = Some(vec![format!("{:064x}", DATA)]);
        l
    }

    fn data_word() -> Vec<u8> {
        B256::from(U256::from(DATA)).to_vec()
    }

    fn staticcall(depth: u64, callee: Address) -> StructLog {
        let args = [
            U256::from(100_000),
            word(callee),
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
        ];
        log("STATICCALL", depth, 1_000_000, &args, 0)
    }

    /// The log after a frameless read, with the read's result on its stack.
    fn result(depth: u64, value: U256) -> StructLog {
        log("JUMPDEST", depth, 900_000, &[value], 0)
    }

    fn only_call(updates: &[StateUpdate]) -> &IStateUpdateTypes::Call {
        let calls: Vec<_> = updates
            .iter()
            .filter_map(|u| match u {
                StateUpdate::Call(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1, "{updates:?}");
        calls[0]
    }

    #[test]
    fn a_call_pins_what_its_callee_returned() {
        let tree = split(
            vec![
                call(1, 1_000_000, C),
                exit("RETURN", 2),
                resume(1, 900_000, true),
            ],
            &[],
        );
        let call = only_call(&tree.frames[0].updates);
        assert_eq!(call.resultHash, result_hash(true, &data_word()));
    }

    #[test]
    fn a_caught_revert_is_pinned_as_a_failure() {
        let tree = split(
            vec![
                call(1, 1_000_000, C),
                exit("REVERT", 2),
                resume(1, 900_000, false),
            ],
            &[],
        );
        let call = only_call(&tree.frames[0].updates);
        assert_eq!(call.resultHash, result_hash(false, &data_word()));
    }

    /// An exceptional halt returns no data, so the SDK can't tell it from its own failures.
    #[test]
    fn a_halted_call_stays_unpinned() {
        let tree = split(
            vec![
                call(1, 1_000_000, C),
                log("INVALID", 2, 900_000, &[], 0),
                resume(1, 900_000, false),
            ],
            &[],
        );
        assert_eq!(only_call(&tree.frames[0].updates).resultHash, B256::ZERO);
    }

    /// A call into an account without code opens no frame and returns nothing.
    #[test]
    fn a_frameless_call_pins_an_empty_success() {
        let tree = split(vec![call(1, 1_000_000, C), resume(1, 900_000, true)], &[]);
        let call = only_call(&tree.frames[0].updates);
        assert_eq!(call.resultHash, result_hash(true, &[]));
    }

    #[test]
    fn a_read_is_checked_where_it_happened_after_the_target_is_brought_up_to_date() {
        let tree = split(
            vec![
                sstore(1, slot(1), 10),
                staticcall(1, C),
                // The callee reads storage, which can be the target's.
                log("SLOAD", 2, 950_000, &[U256::ZERO], 0),
                exit("RETURN", 2),
                resume(1, 900_000, true),
                sstore(1, slot(2), 20),
            ],
            &[],
        );
        let updates = &tree.frames[0].updates;
        assert_eq!(updates.len(), 3, "{updates:?}");
        assert!(matches!(&updates[0], StateUpdate::Store(s) if s.slot == slot(1)));
        let StateUpdate::StaticCallCheck(check) = &updates[1] else {
            panic!("a STATICCALL_CHECK, got {:?}", updates[1]);
        };
        assert_eq!(check.target, C);
        assert_eq!(check.resultHash, result_hash(true, &data_word()));
        assert!(matches!(&updates[2], StateUpdate::Store(s) if s.slot == slot(2)));
    }

    /// A callee that reads no state may be pinned by its code, where its check would be.
    #[test]
    fn a_stateless_read_is_pinned_by_its_code_where_it_happened() {
        let tree = split(
            vec![
                sstore(1, slot(1), 10),
                staticcall(1, C),
                log("CALLDATALOAD", 2, 950_000, &[U256::ZERO], 0),
                exit("RETURN", 2),
                resume(1, 900_000, true),
                sstore(1, slot(2), 20),
            ],
            &[],
        );
        // Where its check would be, after the target is brought up to date: the store, the
        // check, the marker of C's code, the store.
        let mut updates = tree.frames[0].updates.clone();
        assert!(
            matches!(
                updates.as_slice(),
                [
                    StateUpdate::Store(a),
                    StateUpdate::StaticCallCheck(read),
                    StateUpdate::CodehashCheck(code),
                    StateUpdate::Store(b),
                ] if a.slot == slot(1) && read.target == C && code.account == C && b.slot == slot(2)
            ),
            "{updates:?}"
        );
        let code = std::collections::HashMap::from([(C, Bytes::from_static(&[0xfe]))]);
        crate::observe::resolve_code_sizes(&mut updates, &code).unwrap();
        assert!(
            matches!(
                updates.as_slice(),
                [StateUpdate::Store(_), StateUpdate::CodehashCheck(c), StateUpdate::Store(_)]
                    if c.account == C && c.codehash == keccak256([0xfeu8])
            ),
            "{updates:?}"
        );
    }

    /// B bumps and makes one 300k stateless read, so all but 20k of its 320k native gas is the
    /// read: a proof verifier, say.
    fn root_calls_a_reader() -> Vec<StructLog> {
        let mut read = staticcall(2, C);
        read.gas = 990_000;
        vec![
            bump(1, 1),
            call(1, 1_000_000, B),
            bump(2, 1),
            read,
            log("CALLDATALOAD", 3, 980_000, &[U256::ZERO], 0),
            exit("RETURN", 3),
            resume(2, 690_000, true),
            resume(1, 680_000, true),
        ]
    }

    /// A signed frame pins its stateless reads by code, so nesting saves running them, and a
    /// frame that is mostly one such read nests where a native `CALL` would run it.
    #[test]
    fn a_frame_nests_for_the_stateless_read_it_pins() {
        let tree = split(root_calls_a_reader(), &[B]);
        assert_eq!(tree.frames.len(), 2, "{:?}", tree.frames[0].updates);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "NESTED"]);
        // Resolved, the read is pinned by C's code and its 300k leaves the call gas.
        let mut updates = tree.frames[1].updates.clone();
        let code = HashMap::from([(C, Bytes::from_static(&[0xfe]))]);
        let pinned = crate::observe::resolve_code_sizes(&mut updates, &code).unwrap();
        assert_eq!(pinned, 300_000);
        assert!(
            matches!(
                updates.as_slice(),
                [StateUpdate::Store(_), StateUpdate::CodehashCheck(c)]
                    if c.account == C && c.codehash == keccak256([0xfeu8])
            ),
            "{updates:?}"
        );
    }

    /// A call whose reads can't be pinned (it carries authorizations) runs them nested or not,
    /// so the frame doesn't nest for them.
    #[test]
    fn a_frame_does_not_nest_for_a_read_it_cannot_pin() {
        let tree = compute_frame_tree_canonical_running_reads(
            trace(root_calls_a_reader()),
            ROOT,
            &|a| a == B,
            &NESTING_COST_MODEL_V1,
        )
        .expect("frame tree");
        assert_eq!(tree.frames.len(), 1, "{:?}", tree.frames[0].updates);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL"]);
        assert!(
            !tree.frames[0]
                .updates
                .iter()
                .any(crate::observe::is_code_marker),
            "{:?}",
            tree.frames[0].updates
        );
    }

    /// A hypothetical tree runs every stateless read, nested or not, so the read saves nothing
    /// and the frame doesn't pay for its overhead.
    #[test]
    fn a_hypothetical_frame_does_not_nest_for_a_read_it_runs() {
        let tree = compute_frame_tree_hypothetical(
            trace(root_calls_a_reader()),
            ROOT,
            &BTreeSet::from([B]),
            &NESTING_COST_MODEL_V1,
        )
        .expect("frame tree");
        assert_eq!(tree.frames.len(), 1, "{:?}", tree.frames[0].updates);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL"]);
    }

    /// A frame that makes the same stateless read twice settles one `STATICCALL_CHECK`, so a
    /// hypothetical tree, which runs its reads, counts that read's gas once (#283). Counted
    /// twice, the second 300k run would cancel the first's saving and the frame would be pruned.
    #[test]
    fn a_repeated_read_is_run_once_when_sizing_a_frame() {
        let read = |gas: u64| {
            let mut read = staticcall(2, C);
            read.gas = gas;
            vec![
                read,
                log("CALLDATALOAD", 3, gas - 10_000, &[U256::ZERO], 0),
                exit("RETURN", 3),
                resume(2, gas - 300_000, true),
            ]
        };
        let logs = [
            vec![bump(1, 1), call(1, 1_000_000, B), bump(2, 1)],
            read(990_000),
            read(690_000),
            vec![resume(1, 380_000, true)],
        ]
        .concat();
        let tree = compute_frame_tree_hypothetical(
            trace(logs),
            ROOT,
            &BTreeSet::from([B]),
            &NESTING_COST_MODEL_V1,
        )
        .expect("frame tree");
        assert_eq!(tree.frames.len(), 2, "{:?}", tree.frames[0].updates);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "NESTED"]);
        let checks = tree.frames[1]
            .updates
            .iter()
            .filter(|u| matches!(u, StateUpdate::StaticCallCheck(_)))
            .count();
        assert_eq!(checks, 1, "{:?}", tree.frames[1].updates);
    }

    /// A frame whose gas is mostly a 300k read of its own contract (a view it calls on itself)
    /// settles that read as its own computation, unchecked, so it nests. Checked, the read would
    /// run again at settlement, cancel what nesting saves, and the frame would stay a `CALL`.
    #[test]
    fn a_frame_nests_for_a_read_of_itself() {
        let mut read = staticcall(2, B);
        read.gas = 990_000;
        let logs = vec![
            sstore(1, slot(1), 10),
            call(1, 1_000_000, B),
            sstore(2, slot(5), 50),
            read,
            log("SLOAD", 3, 980_000, &[U256::ZERO], 0),
            exit("RETURN", 3),
            resume(2, 690_000, true),
            resume(1, 680_000, true),
        ];
        let tree = what_if(logs, &[B]);
        assert_eq!(tree.frames.len(), 2, "{:?}", tree.frames[0].updates);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "NESTED"]);
        assert!(
            !tree.frames[1]
                .updates
                .iter()
                .any(|u| matches!(u, StateUpdate::StaticCallCheck(_))),
            "{:?}",
            tree.frames[1].updates
        );
    }

    /// An owned contract a frame calls inside a read of itself runs in that read's static
    /// context and can write nothing, so the call is checked as a read rather than nested.
    #[test]
    fn a_call_in_a_read_of_itself_is_checked_not_nested() {
        let mut read = staticcall(2, B);
        read.gas = 990_000;
        let logs = vec![
            sstore(1, slot(1), 10),
            call(1, 1_000_000, B),
            sstore(2, slot(5), 50),
            read,
            call(3, 950_000, C),
            log("SLOAD", 4, 940_000, &[U256::ZERO], 0),
            exit("RETURN", 4),
            resume(3, 700_000, true),
            exit("RETURN", 3),
            resume(2, 690_000, true),
            resume(1, 680_000, true),
        ];
        let tree = what_if(logs, &[B, C]);
        assert_eq!(tree.frames.len(), 2, "{:?}", tree.frames[0].updates);
        assert!(
            matches!(
                tree.frames[1].updates.as_slice(),
                [StateUpdate::Store(_), StateUpdate::StaticCallCheck(read)]
                    if read.target == C && read.resultHash == result_hash(true, &data_word())
            ),
            "{:?}",
            tree.frames[1].updates
        );
    }

    /// Two reads that ran the same code settle as one check of it, so they're priced as one.
    #[test]
    fn reads_of_the_same_code_settle_as_one_code_check() {
        // Two reads of C with different results, so neither check replaces the other.
        let read = |exit_op: &str, success: bool| {
            vec![
                staticcall(1, C),
                log("CALLDATALOAD", 2, 950_000, &[U256::ZERO], 0),
                exit(exit_op, 2),
                resume(1, 900_000, success),
            ]
        };
        let tree = split([read("RETURN", true), read("REVERT", false)].concat(), &[]);
        let updates = &tree.frames[0].updates;
        let markers = |u: &[StateUpdate]| {
            u.iter()
                .filter(|u| crate::observe::is_code_marker(u))
                .count()
        };
        assert_eq!(markers(updates), 2, "{updates:?}");
        let pinned = settled_program(updates, true);
        assert_eq!(markers(&pinned), 1, "{pinned:?}");
        assert!(
            !pinned
                .iter()
                .any(|u| matches!(u, StateUpdate::StaticCallCheck(_)))
        );
        let run = settled_program(updates, false);
        assert_eq!(markers(&run), 0, "{run:?}");
    }

    /// A historical transaction's code can't be fetched as it ran, so a hypothetical tree
    /// checks a stateless read by running it, with no code markers left over for pricing.
    #[test]
    fn a_hypothetical_tree_checks_stateless_reads_by_running_them() {
        let tree = compute_frame_tree_hypothetical(
            trace(vec![
                sstore(1, slot(1), 10),
                staticcall(1, C),
                log("CALLDATALOAD", 2, 950_000, &[U256::ZERO], 0),
                exit("RETURN", 2),
                resume(1, 900_000, true),
                sstore(1, slot(2), 20),
            ]),
            ROOT,
            &BTreeSet::new(),
            &NESTING_COST_MODEL_V1,
        )
        .expect("frame tree");
        assert!(
            matches!(
                tree.frames[0].updates.as_slice(),
                [StateUpdate::Store(_), StateUpdate::StaticCallCheck(read), StateUpdate::Store(_)]
                    if read.target == C
            ),
            "{:?}",
            tree.frames[0].updates
        );
    }

    #[test]
    fn reads_of_precompiles_are_not_checked() {
        let ecrecover = Address::with_last_byte(1);
        let tree = split(
            vec![staticcall(1, ecrecover), resume(1, 900_000, true)],
            &[],
        );
        assert!(tree.frames[0].updates.is_empty());
    }

    #[test]
    fn balance_and_code_reads_are_checked() {
        let tree = split(
            vec![
                log("BALANCE", 1, 1_000_000, &[word(C)], 0),
                result(1, U256::from(77)),
                log("SELFBALANCE", 1, 1_000_000, &[], 0),
                result(1, U256::from(5)),
                log("EXTCODEHASH", 1, 1_000_000, &[word(C)], 0),
                result(1, U256::from(0xabc)),
                log("EXTCODESIZE", 1, 1_000_000, &[word(B)], 0),
                result(1, U256::ZERO),
            ],
            &[],
        );
        let updates = &tree.frames[0].updates;
        assert!(
            matches!(&updates[0], StateUpdate::BalanceCheck(b) if b.account == C && b.balance == U256::from(77))
        );
        assert!(
            matches!(&updates[1], StateUpdate::BalanceCheck(b) if b.account == ROOT && b.balance == U256::from(5))
        );
        assert!(
            matches!(&updates[2], StateUpdate::CodehashCheck(c) if c.account == C && c.codehash == B256::from(U256::from(0xabc)))
        );
        assert!(
            matches!(&updates[3], StateUpdate::CodehashCheck(c) if c.account == B && c.codehash.is_zero())
        );
    }

    /// A code copy is pinned by the copied account's code, checked against the bytes the trace
    /// copied once that code is fetched (#269).
    #[test]
    fn a_code_copy_is_checked() {
        let mut next = result(1, U256::ZERO);
        next.memory = Some(vec![format!("0a0b0c{}", "00".repeat(29))]);
        let tree = split(
            vec![
                log(
                    "EXTCODECOPY",
                    1,
                    1_000_000,
                    &[word(C), U256::ZERO, U256::from(1), U256::from(3)],
                    0,
                ),
                next,
            ],
            &[],
        );
        let mut updates = tree.frames[0].updates.clone();
        assert_eq!(crate::observe::unresolved_code_accounts(&updates), vec![C]);
        let wrong = HashMap::from([(C, Bytes::from_static(&[0xff, 0x0a, 0x0b, 0xff]))]);
        assert!(crate::observe::resolve_code_sizes(&mut updates.clone(), &wrong).is_err());
        let code = Bytes::from_static(&[0xff, 0x0a, 0x0b, 0x0c]);
        crate::observe::resolve_code_sizes(&mut updates, &HashMap::from([(C, code.clone())]))
            .unwrap();
        assert!(
            matches!(updates.as_slice(), [StateUpdate::CodehashCheck(c)]
                if c.account == C && c.codehash == keccak256(&code)),
            "{updates:?}"
        );
    }

    /// Reads inside a callee that replays natively aren't the program's to pin.
    #[test]
    fn reads_inside_a_native_call_are_not_checked() {
        let tree = split(
            vec![
                call(1, 1_000_000, C),
                log("BALANCE", 2, 900_000, &[word(B)], 0),
                result(2, U256::from(1)),
                resume(1, 800_000, true),
            ],
            &[],
        );
        assert_eq!(kinds(&tree.frames[0].updates), ["CALL"]);
    }

    #[test]
    fn a_create_pins_its_address() {
        let deployed = Address::repeat_byte(0xde);
        let tree = split(
            vec![
                log(
                    "CREATE",
                    1,
                    1_000_000,
                    &[U256::ZERO, U256::ZERO, U256::ZERO],
                    0,
                ),
                stop(2, 900_000),
                log("JUMPDEST", 1, 800_000, &[word(deployed)], 0),
            ],
            &[],
        );
        let StateUpdate::Create(create) = &tree.frames[0].updates[0] else {
            panic!("a CREATE");
        };
        assert_eq!(create.expected, deployed);
    }

    /// A STORE flushed ahead of the `CREATE` doesn't take its pin.
    #[test]
    fn a_create_after_a_store_pins_its_address() {
        let deployed = Address::repeat_byte(0xde);
        let tree = split(
            vec![
                sstore(1, slot(1), 10),
                log(
                    "CREATE",
                    1,
                    1_000_000,
                    &[U256::ZERO, U256::ZERO, U256::ZERO],
                    0,
                ),
                stop(2, 900_000),
                log("JUMPDEST", 1, 800_000, &[word(deployed)], 0),
            ],
            &[],
        );
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CREATE"]);
        let StateUpdate::Create(create) = &tree.frames[0].updates[1] else {
            panic!("a CREATE");
        };
        assert_eq!(create.expected, deployed);
    }

    /// A nested frame pruned back into a `CALL` restores a pinned one.
    #[test]
    fn a_pruned_frame_restores_a_pinned_call() {
        let tree = split(root_calls(B, 0, 1_000_000, 995_000), &[B]);
        assert_eq!(tree.frames.len(), 1);
        let call = only_call(&tree.frames[0].updates);
        assert_eq!(call.resultHash, result_hash(true, &[]));
    }

    #[test]
    fn eligible_callee_becomes_its_own_frame() {
        let tree = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        assert_eq!(tree.frames.len(), 2);

        let root = &tree.frames[0];
        assert_eq!(kinds(&root.updates), ["STORE", "STORE", "NESTED"]);
        assert_eq!(root.children, vec![1]);
        assert_eq!(root.transition_index, Some(U256::ZERO));

        let b = &tree.frames[1];
        assert_eq!(b.target, B);
        assert_eq!(b.caller, ROOT);
        assert_eq!(b.transition_index, Some(U256::ZERO));
        assert_eq!(b.calldata_hash, keccak256([]));
        assert_eq!(
            stores(&b.updates),
            vec![(slot(5), slot(50)), (STATE_TRACKER_SLOT, slot(1))]
        );
        assert_eq!(tree.call_gas_total, 0, "nothing replays natively");
        assert_eq!(tree.counter_moves, BTreeSet::from([ROOT, B]));
    }

    #[test]
    fn without_a_nestable_callee_the_root_program_is_the_canonical_program() {
        let logs = root_calls(B, 0, 1_000_000, 100_000);
        let canonical = crate::trace::compute_state_updates_canonical(trace(logs.clone()), ROOT)
            .unwrap()
            .0;
        let tree = split(logs, &[]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(
            encoded_program(&tree.frames[0].updates),
            encoded_program(&canonical)
        );
        assert_eq!(kinds(&canonical), ["STORE", "STORE", "CALL"]);
        assert_eq!(tree.call_gas_total, 900_000);
    }

    #[test]
    fn callee_that_writes_before_bumping_stays_a_call() {
        let logs = vec![
            bump(1, 1),
            call(1, 1_000_000, B),
            sstore(2, slot(5), 50),
            bump(2, 1),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL"]);
        assert!(
            tree.counter_moves.contains(&B),
            "a native call still pins B"
        );
    }

    #[test]
    fn callee_without_the_interface_stays_a_call() {
        let tree = split(root_calls(B, 0, 1_000_000, 100_000), &[C]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "STORE", "CALL"]);
    }

    #[test]
    fn cheap_callee_is_cheaper_as_a_call() {
        let tree = split(root_calls(B, 0, 1_000_000, 995_000), &[B]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "STORE", "CALL"]);
        assert_eq!(
            tree.call_gas_total, 5_000,
            "the restored call replays natively"
        );
    }

    /// A pruned frame replays as one native call; what its callee spent leaves out the `CALL`
    /// opcode's own cost.
    #[test]
    fn pruned_frame_counts_its_callee_gas_without_the_call_opcode() {
        let mut call = call(1, 1_000_000, B);
        call.gas_cost = 902_600;
        let mut entry = bump(2, 1);
        entry.gas = 900_000;
        let logs = vec![
            bump(1, 1),
            call,
            entry,
            stop(2, 895_000),
            resume(1, 1_000_000 - 902_600 + 895_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1, "B is too cheap to nest");
        assert_eq!(tree.call_gas_total, 7_600);
        assert_eq!(tree.callee_gas_total, 5_000);
    }

    fn stop(depth: u64, gas: u64) -> StructLog {
        log("STOP", depth, gas, &[], 0)
    }

    /// A pruned frame replays as one native call, so the calls it made itself are not counted
    /// again on top of its native gas.
    #[test]
    fn pruned_frame_with_an_inner_call_counts_its_native_gas_once() {
        let logs = vec![
            bump(1, 1),
            call(1, 1_000_000, B),
            bump(2, 1),
            call(2, 990_000, C),
            stop(3, 989_000),
            resume(2, 985_000, true),
            resume(1, 980_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1, "B is too cheap to nest");
        assert_eq!(tree.call_gas_total, 20_000, "only the call into B replays");
    }

    #[test]
    fn pruned_parent_of_a_pruned_child_counts_the_subtree_once() {
        let logs = vec![
            bump(1, 1),
            call(1, 1_000_000, B),
            bump(2, 1),
            call(2, 990_000, C),
            bump(3, 1),
            resume(2, 985_000, true),
            resume(1, 980_000, true),
        ];
        let tree = split(logs, &[B, C]);
        assert_eq!(tree.frames.len(), 1, "neither callee pays for nesting");
        assert_eq!(tree.call_gas_total, 20_000);
    }

    /// A nested frame that reverts leaves no op behind, so the calls it made replay nowhere.
    #[test]
    fn calls_inside_a_reverted_nested_frame_are_not_counted() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            bump(2, 1),
            call(2, 2_990_000, C),
            stop(3, 2_989_000),
            resume(2, 2_985_000, true),
            resume(1, 100_000, false),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE"]);
        assert_eq!(tree.call_gas_total, 0);
    }

    fn create2(depth: u64, gas: u64) -> StructLog {
        log(
            "CREATE2",
            depth,
            gas,
            &[U256::ZERO, U256::ZERO, U256::ZERO, U256::from(7)],
            0,
        )
    }

    fn split_err(logs: Vec<StructLog>) -> String {
        compute_frame_tree_canonical(trace(logs), ROOT, &|_| false, &NESTING_COST_MODEL_V1)
            .expect_err("a failed emitted create cannot settle")
            .to_string()
    }

    #[test]
    fn create_whose_initcode_reverted_is_rejected() {
        let logs = vec![
            bump(1, 1),
            create2(1, 1_000_000),
            stop(2, 950_000),
            resume(1, 940_000, false),
        ];
        assert!(split_err(logs).contains("CREATE/CREATE2 at depth 1 failed"));
    }

    /// A collision or an unaffordable endowment fails before any initcode runs.
    #[test]
    fn create_that_failed_without_a_frame_is_rejected() {
        let logs = vec![bump(1, 1), create2(1, 1_000_000), resume(1, 968_000, false)];
        assert!(split_err(logs).contains("CREATE/CREATE2 at depth 1 failed"));
    }

    #[test]
    fn failed_create_inside_a_native_call_replays_with_the_call() {
        let logs = vec![
            bump(1, 1),
            call(1, 1_000_000, C),
            create2(2, 990_000),
            stop(3, 980_000),
            resume(2, 970_000, false),
            resume(1, 960_000, true),
        ];
        let tree = split(logs, &[]);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL"]);
        assert_eq!(tree.create_gas_total, 0);
    }

    #[test]
    fn create_in_the_root_program_counts_its_gas_apart_from_calls() {
        let logs = vec![
            bump(1, 1),
            create2(1, 1_000_000),
            stop(2, 950_000),
            resume(1, 940_000, true),
        ];
        let tree = split(logs, &[]);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CREATE"]);
        assert_eq!(tree.create_gas_total, 60_000);
        assert_eq!(tree.call_gas_total, 0);
    }

    #[test]
    fn create_that_enters_no_frame_is_counted_inline() {
        let logs = vec![bump(1, 1), create2(1, 1_000_000), resume(1, 968_000, true)];
        let tree = split(logs, &[]);
        assert_eq!(tree.create_gas_total, 32_000);
    }

    #[test]
    fn create_in_a_kept_nested_frame_is_counted_and_not_a_saving() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            bump(2, 1),
            create2(2, 2_990_000),
            stop(3, 2_980_000),
            resume(2, 2_970_000, true),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 2);
        assert_eq!(kinds(&tree.frames[1].updates), ["STORE", "CREATE"]);
        assert_eq!(tree.create_gas_total, 20_000);
        assert_eq!(tree.call_gas_total, 0);
    }

    /// A pruned frame replays as one native call, so its create is inside that call's gas.
    #[test]
    fn create_in_a_pruned_frame_is_counted_once_as_its_call() {
        let logs = vec![
            bump(1, 1),
            call(1, 1_000_000, B),
            bump(2, 1),
            create2(2, 990_000),
            stop(3, 980_000),
            resume(2, 970_000, true),
            resume(1, 960_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1, "B is too cheap to nest");
        assert_eq!(tree.create_gas_total, 0);
        assert_eq!(tree.call_gas_total, 40_000);
    }

    #[test]
    fn create_inside_a_reverted_delegatecall_is_not_counted() {
        let logs = vec![
            bump(1, 1),
            delegatecall(1, 1_000_000, LIB),
            create2(2, 990_000),
            stop(3, 980_000),
            resume(2, 970_000, true),
            resume(1, 960_000, false),
        ];
        let tree = split(logs, &[]);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE"]);
        assert_eq!(tree.create_gas_total, 0);
    }

    #[test]
    fn calls_inside_a_reverted_delegatecall_are_not_counted() {
        let logs = vec![
            bump(1, 1),
            delegatecall(1, 1_000_000, LIB),
            call(2, 990_000, C),
            stop(3, 989_000),
            resume(2, 985_000, true),
            resume(1, 980_000, false),
        ];
        let tree = split(logs, &[]);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE"]);
        assert_eq!(tree.call_gas_total, 0);
    }

    #[test]
    fn cheap_frame_in_front_of_an_expensive_one_stays_nested() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            bump(2, 1),
            call(2, 2_990_000, C),
            bump(3, 1),
            resume(2, 100_000, true),
            resume(1, 95_000, true),
        ];
        let tree = split(logs, &[B, C]);
        let targets: Vec<Address> = tree.frames.iter().map(|f| f.target).collect();
        assert_eq!(
            targets,
            vec![ROOT, B, C],
            "B alone computes ~5k, C carries it"
        );
    }

    #[test]
    fn cheap_frames_all_the_way_down_are_calls() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            bump(2, 1),
            call(2, 2_995_000, C),
            bump(3, 1),
            resume(2, 2_990_000, true),
            resume(1, 2_985_000, true),
        ];
        let tree = split(logs, &[B, C]);
        assert_eq!(tree.frames.len(), 1);
    }

    #[test]
    fn storage_and_log_gas_do_not_count_as_savings() {
        let mut logs = root_calls(B, 0, 1_000_000, 100_000);
        logs[4].gas_cost = 880_000;
        let tree = split(logs, &[B]);
        assert_eq!(
            tree.frames.len(),
            1,
            "replay pays the same writes, so nothing is saved"
        );
    }

    #[test]
    fn reverted_callee_leaves_no_frame_and_no_op() {
        let mut logs = root_calls(B, 0, 1_000_000, 100_000);
        logs[5] = resume(1, 100_000, false);
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "STORE"]);
        assert!(tree.root_children_free());
    }

    impl FrameTreeExtract {
        fn root_children_free(&self) -> bool {
            self.frames[0].children.is_empty()
        }
    }

    #[test]
    fn chain_is_split_in_pre_order() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            bump(2, 1),
            call(2, 2_000_000, C),
            bump(3, 1),
            sstore(3, slot(9), 90),
            resume(2, 1_000_000, true),
            sstore(2, slot(5), 50),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B, C]);
        let targets: Vec<Address> = tree.frames.iter().map(|f| f.target).collect();
        assert_eq!(targets, vec![ROOT, B, C]);
        assert_eq!(tree.frames[0].children, vec![1]);
        assert_eq!(tree.frames[1].children, vec![2]);
        assert_eq!(tree.frames[2].caller, B);
        // Slice before the boundary, the NESTED op, then a final slice holding only what
        // changed since: the tracker was already emitted.
        assert_eq!(kinds(&tree.frames[1].updates), ["STORE", "NESTED", "STORE"]);
        assert_eq!(stores(&tree.frames[1].updates)[1], (slot(5), slot(50)));
    }

    #[test]
    fn cycle_gives_the_root_contract_two_frames() {
        let logs = vec![
            bump(1, 1),
            sstore(1, slot(1), 10),
            call(1, 3_000_000, B),
            bump(2, 1),
            call(2, 2_000_000, ROOT),
            bump(3, 2),
            sstore(3, slot(2), 20),
            resume(2, 1_000_000, true),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B, ROOT]);
        assert_eq!(tree.frames.len(), 3);
        let inner = &tree.frames[2];
        assert_eq!(inner.target, ROOT);
        assert_eq!(inner.caller, B);
        assert_eq!(inner.transition_index, Some(U256::from(1)));
        // The outer root frame's final slice re-asserts what the inner frame wrote.
        assert_eq!(
            stores(&tree.frames[0].updates).last(),
            Some(&(STATE_TRACKER_SLOT, slot(2)))
        );
        assert!(stores(&tree.frames[0].updates).contains(&(slot(2), slot(20))));
        // ...but never before the NESTED op that applies it.
        let before_nested: Vec<_> = tree.frames[0]
            .updates
            .iter()
            .take_while(|u| !matches!(u, StateUpdate::Nested(_)))
            .cloned()
            .collect();
        assert!(!stores(&before_nested).contains(&(slot(2), slot(20))));
    }

    /// The root's stores after its last boundary op: what it leaves once its callees have run.
    fn root_stores_after_boundary(tree: &FrameTreeExtract) -> Vec<(B256, B256)> {
        let updates = &tree.frames[0].updates;
        let boundary = updates
            .iter()
            .rposition(|u| matches!(u, StateUpdate::Nested(_) | StateUpdate::Call(_)))
            .expect("a boundary op");
        stores(&updates[boundary + 1..])
    }

    /// The log that closes a nested frame is the parent's next opcode, which can itself be an
    /// effect: `PUSH slot; CALL; SSTORE` stores the success flag straight off the stack.
    #[test]
    fn an_effect_resuming_the_parent_after_a_nested_frame_is_kept() {
        let mut store_flag = sstore(1, slot(9), 0);
        store_flag.stack = Some(vec![U256::from(1), slot(9).into()]);
        store_flag.gas = 100_000;
        let logs = vec![bump(1, 1), call(1, 3_000_000, B), bump(2, 1), store_flag];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 2);
        assert_eq!(root_stores_after_boundary(&tree), vec![(slot(9), slot(1))]);
    }

    #[test]
    fn root_restoring_a_slot_its_nested_frame_overwrote_is_reasserted() {
        let logs = vec![
            bump(1, 1),
            sstore(1, slot(1), 5),
            call(1, 3_000_000, B),
            bump(2, 1),
            call(2, 2_000_000, ROOT),
            bump(3, 2),
            sstore(3, slot(1), 7),
            resume(2, 1_000_000, true),
            resume(1, 100_000, true),
            sstore(1, slot(1), 5),
        ];
        let tree = split(logs, &[B, ROOT]);
        assert_eq!(tree.frames.len(), 3);
        assert!(stores(&tree.frames[2].updates).contains(&(slot(1), slot(7))));
        assert!(root_stores_after_boundary(&tree).contains(&(slot(1), slot(5))));
    }

    #[test]
    fn root_restoring_a_slot_a_native_reentrant_call_overwrote_is_reasserted() {
        let logs = vec![
            bump(1, 1),
            sstore(1, slot(1), 5),
            call(1, 3_000_000, C),
            call(2, 2_000_000, ROOT),
            sstore(3, slot(1), 7),
            resume(2, 1_000_000, true),
            resume(1, 100_000, true),
            sstore(1, slot(1), 5),
        ];
        let tree = split(logs, &[]);
        assert_eq!(tree.frames.len(), 1);
        assert!(root_stores_after_boundary(&tree).contains(&(slot(1), slot(5))));
    }

    #[test]
    fn callee_called_twice_gets_consecutive_indices() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            bump(2, 1),
            resume(1, 2_000_000, true),
            call(1, 2_000_000, B),
            bump(2, 2),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B]);
        let indices: Vec<_> = tree.frames.iter().map(|f| f.transition_index).collect();
        assert_eq!(
            indices,
            vec![Some(U256::ZERO), Some(U256::ZERO), Some(U256::from(1))]
        );
        assert_eq!(tree.frames[0].children, vec![1, 2]);
    }

    #[test]
    fn proxy_callee_bumping_through_delegatecall_is_eligible() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            delegatecall(2, 2_900_000, LIB),
            bump(3, 1),
            sstore(3, slot(5), 50),
            resume(2, 200_000, true),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 2);
        assert_eq!(
            stores(&tree.frames[1].updates),
            vec![(slot(5), slot(50)), (STATE_TRACKER_SLOT, slot(1))]
        );
    }

    #[test]
    fn self_call_before_the_bump_keeps_the_outer_frame_a_call() {
        let logs = vec![
            bump(1, 1),
            call(1, 3_000_000, B),
            call(2, 2_900_000, B),
            bump(3, 1),
            resume(2, 200_000, true),
            resume(1, 100_000, true),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL"]);
    }

    #[test]
    fn transient_storage_in_the_callee_keeps_it_a_call() {
        let mut logs = root_calls(B, 0, 1_000_000, 100_000);
        logs.insert(
            4,
            log("TSTORE", 2, 600_000, &[U256::from(1), U256::from(1)], 0),
        );
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1);
        assert!(
            tree.skipped_opcodes.is_empty(),
            "the native call carries it, not a program"
        );
    }

    fn what_if(logs: Vec<StructLog>, owned: &[Address]) -> FrameTreeExtract {
        compute_frame_tree_hypothetical(
            trace(logs),
            ROOT,
            &owned.iter().copied().collect(),
            &NESTING_COST_MODEL_V1,
        )
        .expect("frame tree")
    }

    /// The root writes slot 1, then calls B and C in turn; each writes slot 5. Nothing touches
    /// a transition counter, as in code that never integrated the SDK.
    fn historical_root_calls_b_then_c() -> Vec<StructLog> {
        vec![
            sstore(1, slot(1), 10),
            call(1, 1_000_000, B),
            sstore(2, slot(5), 50),
            resume(1, 100_000, true),
            call(1, 1_000_000, C),
            sstore(2, slot(5), 60),
            resume(1, 100_000, true),
        ]
    }

    #[test]
    fn only_owned_callees_become_frames_in_a_what_if() {
        let tree = what_if(historical_root_calls_b_then_c(), &[C]);
        assert_eq!(tree.frames.len(), 2);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL", "NESTED"]);
        let c = &tree.frames[1];
        assert_eq!(c.target, C);
        assert_eq!(c.caller, ROOT);
        assert_eq!(c.transition_index, Some(U256::ZERO));
        assert_eq!(stores(&c.updates), vec![(slot(5), slot(60))]);
    }

    #[test]
    fn a_what_if_owning_nothing_but_the_root_is_the_canonical_program() {
        let logs = historical_root_calls_b_then_c();
        let canonical = compute_state_updates_canonical(trace(logs.clone()), ROOT)
            .unwrap()
            .0;
        let tree = what_if(logs, &[]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(
            encoded_program(&tree.frames[0].updates),
            encoded_program(&canonical)
        );
    }

    /// C is owned but only reached through B, which is not: it runs inside B's native call.
    #[test]
    fn an_owned_contract_behind_a_foreign_one_stays_inside_its_call() {
        let logs = vec![
            sstore(1, slot(1), 10),
            call(1, 1_000_000, B),
            call(2, 900_000, C),
            sstore(3, slot(5), 50),
            resume(2, 100_000, true),
            resume(1, 50_000, true),
        ];
        let tree = what_if(logs, &[C]);
        assert_eq!(tree.frames.len(), 1);
        assert_eq!(kinds(&tree.frames[0].updates), ["STORE", "CALL"]);
    }

    #[test]
    fn a_cheap_owned_callee_stays_a_call_in_a_what_if() {
        let logs = vec![
            sstore(1, slot(1), 10),
            call(1, 1_000_000, C),
            sstore(2, slot(5), 60),
            resume(1, 995_000, true),
        ];
        assert_eq!(what_if(logs, &[C]).frames.len(), 1);
    }

    #[test]
    fn an_owned_callee_using_transient_storage_stays_a_call_in_a_what_if() {
        let mut logs = historical_root_calls_b_then_c();
        logs.insert(
            5,
            log("TSTORE", 2, 600_000, &[U256::from(1), U256::from(1)], 0),
        );
        assert_eq!(what_if(logs, &[C]).frames.len(), 1);
    }

    #[test]
    fn reverted_delegatecall_drops_the_frames_opened_inside_it() {
        let logs = vec![
            bump(1, 1),
            delegatecall(1, 3_000_000, LIB),
            call(2, 2_000_000, B),
            bump(3, 1),
            resume(2, 1_000_000, true),
            resume(1, 100_000, false),
        ];
        let tree = split(logs, &[B]);
        assert_eq!(tree.frames.len(), 1);
        assert!(tree.root_children_free());
        assert!(
            !tree.counter_moves.contains(&B),
            "the revert undid B's bump"
        );
    }

    #[test]
    fn same_trace_splits_the_same_way_every_time() {
        let a = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        let b = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        let enc = |t: &FrameTreeExtract| -> Vec<Bytes> {
            t.frames
                .iter()
                .map(|f| encoded_program(&f.updates))
                .collect()
        };
        assert_eq!(enc(&a), enc(&b));
    }

    // ------------------------------------------------------------------------
    // Tree encoding
    // ------------------------------------------------------------------------

    #[test]
    fn encoded_tree_links_parents_to_children() {
        let tree = split(
            vec![
                bump(1, 1),
                call(1, 3_000_000, B),
                bump(2, 1),
                call(2, 2_000_000, C),
                bump(3, 1),
                resume(2, 1_000_000, true),
                resume(1, 100_000, true),
            ],
            &[B, C],
        );
        let selector = FixedBytes::from([0xde, 0xad, 0xbe, 0xef]);
        let encoded =
            encode_frame_tree(&tree.frames, selector, INPUTS, U256::ZERO, 1, 1060).unwrap();

        assert_eq!(encoded.leaves.len(), 4);
        assert_eq!(encoded.leaves[0], expiry_leaf(1, ROOT, 1060));
        assert!(verify(
            &encoded.expiry_proof,
            encoded.root,
            encoded.leaves[0]
        ));
        assert!(verify(
            &encoded.root_proof,
            encoded.root,
            encoded.frame_leaves[0]
        ));
        assert_eq!(
            encoded.frame_leaves[0],
            root_leaf(
                U256::ZERO,
                1,
                ROOT,
                selector,
                INPUTS,
                &encoded.programs[0],
                U256::ZERO
            )
        );

        // The root's NESTED op names B's leaf; B's witness carries C's.
        let (_, args) = <(
            alloy_sol_types::sol_data::Array<crate::types::StateUpdateType>,
            alloy_sol_types::sol_data::Array<alloy_sol_types::sol_data::Bytes>,
        )>::abi_decode_params(&encoded.programs[0])
        .unwrap();
        let nested =
            <IStateUpdateTypes::Nested as SolType>::abi_decode_sequence(args.last().unwrap())
                .unwrap();
        assert_eq!(nested.childLeaf, encoded.frame_leaves[1]);

        let b = <Witness as SolType>::abi_decode(&encoded.root_children[0]).unwrap();
        assert_eq!(b.storageUpdates, encoded.programs[1]);
        assert!(verify(&b.proof, encoded.root, encoded.frame_leaves[1]));
        assert_eq!(b.children, vec![encoded.witnesses[2].clone()]);
        let c = <Witness as SolType>::abi_decode(&b.children[0]).unwrap();
        assert!(verify(&c.proof, encoded.root, encoded.frame_leaves[2]));
        assert_eq!(
            encoded.frame_leaves[2],
            nested_leaf(
                1,
                C,
                U256::ZERO,
                B,
                U256::ZERO,
                keccak256([]),
                &encoded.programs[2]
            )
        );
    }

    #[test]
    fn a_valued_tree_binds_its_value_in_the_root_leaf_only() {
        let tree = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        let selector = FixedBytes::from([0xde, 0xad, 0xbe, 0xef]);
        let value = U256::from(10).pow(U256::from(18));
        let unvalued =
            encode_frame_tree(&tree.frames, selector, INPUTS, U256::ZERO, 1, 1060).unwrap();
        let valued = encode_frame_tree(&tree.frames, selector, INPUTS, value, 1, 1060).unwrap();

        assert_eq!(
            valued.frame_leaves[0],
            root_leaf(
                U256::ZERO,
                1,
                ROOT,
                selector,
                INPUTS,
                &valued.programs[0],
                value
            )
        );
        assert_ne!(valued.frame_leaves[0], unvalued.frame_leaves[0]);
        assert_ne!(valued.root, unvalued.root);
        assert_eq!(valued.frame_leaves[1..], unvalued.frame_leaves[1..]);
        assert_eq!(valued.programs, unvalued.programs);
    }

    #[test]
    fn the_root_leaf_binds_the_chain_id() {
        let tree = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        let selector = FixedBytes::from([0xde, 0xad, 0xbe, 0xef]);
        let encode = |chain_id| {
            encode_frame_tree(&tree.frames, selector, INPUTS, U256::ZERO, chain_id, 1060).unwrap()
        };
        let one = encode(1);
        assert_eq!(
            one.frame_leaves[0],
            root_leaf(
                U256::ZERO,
                1,
                ROOT,
                selector,
                INPUTS,
                &one.programs[0],
                U256::ZERO
            )
        );
        assert!(verify(&one.root_proof, one.root, one.frame_leaves[0]));
        assert_ne!(encode(2).frame_leaves[0], one.frame_leaves[0]);
    }

    /// A non-zero root inputs hash; settlement rejects a zero one.
    const INPUTS: B256 = B256::repeat_byte(0x11);

    #[test]
    fn root_selector_matches_the_slashers_rule() {
        let selector = |data: &[u8]| root_selector(data).0;
        assert_eq!(
            selector(&[0x12, 0x34, 0x56, 0x78, 0x9a]),
            [0x12, 0x34, 0x56, 0x78]
        );
        assert_eq!(
            selector(&[0x12, 0x34, 0x56, 0x78]),
            [0x12, 0x34, 0x56, 0x78]
        );
        // Short calldata signs as zero, not as a zero-padded prefix (`msg.sig`).
        assert_eq!(selector(&[0xab]), [0; 4]);
        assert_eq!(selector(&[0xab, 0xcd, 0xef]), [0; 4]);
        assert_eq!(selector(&[]), [0; 4]);
    }

    #[test]
    fn encoding_rejects_a_zero_inputs_hash() {
        let tree = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        assert!(
            encode_frame_tree(
                &tree.frames,
                FixedBytes::ZERO,
                B256::ZERO,
                U256::ZERO,
                1,
                1060,
            )
            .is_err()
        );
    }

    #[test]
    fn encoding_rejects_a_frame_without_an_index() {
        let mut tree = split(root_calls(B, 0, 1_000_000, 100_000), &[B]);
        tree.frames[1].transition_index = None;
        assert!(
            encode_frame_tree(&tree.frames, FixedBytes::ZERO, INPUTS, U256::ZERO, 1, 1060,)
                .is_err()
        );
    }
}
