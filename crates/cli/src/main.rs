#[cfg(feature = "evmsketch")]
use alloy::consensus::Transaction as _;
use alloy::primitives::B256;
use alloy::{hex, providers::ProviderBuilder};
use alloy_provider::Provider;
use anyhow::{Context as _, Result};
use colored::Colorize;
#[cfg(feature = "evmsketch")]
use gas_analyzer_core::RevertingContext;
use std::env;
use url::Url;

#[cfg(feature = "evmsketch")]
use alloy_eips::BlockNumberOrTag;

/// With `--debug`: print the trace of the CALL behind `ctx` from `arena`, a traced re-run of the
/// failed estimate, so the user sees where the revert starts. Failures here only print a note.
#[cfg(feature = "evmsketch")]
fn print_failed_call_trace(
    arena: Result<gas_analyzer_evmsketch::revert_trace::CallTraceArena>,
    ctx: &RevertingContext,
) {
    use gas_analyzer_evmsketch::revert_trace::render_failed_call;

    let arena = match arena {
        Ok(arena) => arena,
        Err(e) => {
            println!(
                "   Could not trace the failing call: {}",
                redact_rpc_url(&format!("{e:#}"))
            );
            return;
        }
    };
    let colors = colored::control::SHOULD_COLORIZE.should_colorize();
    match render_failed_call(&arena, ctx.target, &ctx.callargs, colors) {
        Some(trace) => {
            println!("\n{}", "=== Failing Call Trace ===".red().bold());
            print!("{trace}");
        }
        None => println!(
            "   Could not trace the failing call: the traced re-run made no failed CALL to {}",
            ctx.target
        ),
    }
}

/// When a replay reverts and the program left out a `TSTORE`, say it may be why: a program has
/// no op for transient storage, so a callback guard that reads back what the root stored
/// (Morpho's `onMorphoFlashLoan`, Bundler3's `initiator()`) sees 0 at replay and reverts (#214).
#[cfg(feature = "evmsketch")]
fn print_transient_storage_hint(skipped_opcodes: &std::collections::HashSet<String>) {
    if skipped_opcodes.contains("TSTORE") {
        println!(
            "   {}: the program's scope writes transient storage (TSTORE), which a program \
             can't express. If a callback reads it back during the replay (a callback guard, \
             say), it sees 0 and reverts (gas-analyzer#214). A TSTORE that is cleared before \
             any call, such as a reentrancy lock, is harmless.",
            "Possible cause".yellow()
        );
    }
}

enum Commands {
    Transaction(String),
    Request(String),
    /// `o <HASH>`: opcode usage report (#161).
    Opcodes(String),
}

struct CliArgs {
    command: Option<Commands>,
    /// Arguments were given but did not form a command (`cli t` with no hash, `cli x <HASH>`).
    /// Distinct from no arguments at all, which just asks for the usage text.
    unrecognized: bool,
    use_anvil: bool,
    debug: bool,
    /// `--owned`: contracts priced as if they had integrated the SDK alongside the root.
    owned: Result<Option<Vec<alloy::primitives::Address>>, String>,
}

fn parse_args() -> CliArgs {
    parse_args_from(&env::args().collect::<Vec<_>>())
}

fn parse_args_from(args: &[String]) -> CliArgs {
    // Check for --anvil flag
    let use_anvil = args.iter().any(|a| a == "--anvil" || a == "--legacy");

    // Check for --debug flag
    let debug = args.iter().any(|a| a == "--debug");

    // `--owned A,B` or `--owned=A,B`; its value is not a positional argument.
    let mut owned_raw = Vec::new();
    let mut owned_given = false;
    let mut positional: Vec<&str> = Vec::new();
    let mut rest = args.iter().map(|s| s.as_str()).peekable();
    while let Some(arg) = rest.next() {
        if arg == "--owned" {
            owned_given = true;
            owned_raw.extend(rest.next_if(|next| !next.starts_with("--")));
        } else if let Some(value) = arg.strip_prefix("--owned=") {
            owned_given = true;
            owned_raw.push(value);
        } else if !arg.starts_with("--") {
            positional.push(arg);
        }
    }
    let owned = owned_raw
        .iter()
        .flat_map(|list| list.split(','))
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| {
            a.parse()
                .map_err(|e| format!("--owned: `{a}` is not an address: {e}"))
        })
        .collect::<Result<Vec<_>, _>>();

    let command = if positional.len() < 3 {
        None
    } else {
        let input_type = positional[1];
        let value = positional[2].to_string();

        match input_type {
            "t" | "tx" => Some(Commands::Transaction(value)),
            "r" | "request" => Some(Commands::Request(value)),
            "d" | "debug" => Some(Commands::Transaction(value)),
            "o" | "opcodes" => Some(Commands::Opcodes(value)),
            _ => None,
        }
    };

    // Without these checks a mistyped `--owned` would silently run the plain analysis instead.
    let owned = match owned {
        _ if !owned_given => Ok(None),
        Ok(list) if list.is_empty() => Err("--owned needs at least one address".to_owned()),
        _ if !matches!(command, Some(Commands::Transaction(_))) => {
            Err("--owned only applies to `t <TX_HASH>`".to_owned())
        }
        owned => owned.map(Some),
    };

    // `debug <hash>` is an alias for `t <hash> --debug`
    let debug = debug
        || positional
            .get(1)
            .is_some_and(|s| *s == "debug" || *s == "d");

    CliArgs {
        unrecognized: command.is_none() && positional.len() > 1,
        command,
        use_anvil,
        debug,
        owned,
    }
}

#[tokio::main]
async fn main() {
    dotenv::dotenv().ok();
    let cli_args = parse_args();

    let log_level = if cli_args.debug { "debug" } else { "info" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level)),
        )
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_target(false)
        // alloy's transport span records the request URL, so `--debug` logs would print it.
        .with_writer(|| RedactingWriter(std::io::stdout()))
        .init();

    let debug = cli_args.debug;
    let result = execute_command(cli_args).await;
    if let Err(e) = result {
        // `{e:#}` keeps the cause chain on one line; `{e:?}` adds the full "Caused by:" list.
        let msg = if debug {
            format!("{e:?}")
        } else {
            format!("{e:#}")
        };
        eprintln!("{}", redact_rpc_url(&msg).red());
        std::process::exit(1);
    }
}

/// `RPC_URL`, read only by the commands that talk to a node. Its value is never put in an
/// error message here, and errors from the HTTP client (which quote the full request URL)
/// pass through [`redact_rpc_url`] before they are printed: node URLs often embed an API key.
fn rpc_url_from_env() -> Result<Url> {
    let raw = env::var("RPC_URL").context(
        "RPC_URL is not set: point it at a node with the debug API for the transaction's \
         network (see .env.example)",
    )?;
    raw.parse().context("RPC_URL is not a valid URL")
}

/// `msg` with every occurrence of the `RPC_URL` value replaced by its scheme and host alone.
fn redact_rpc_url(msg: &str) -> String {
    match env::var("RPC_URL") {
        Ok(raw) => redact_url(msg, raw.trim()),
        Err(_) => msg.to_owned(),
    }
}

/// Log output with the `RPC_URL` value redacted. The fmt layer writes each event with a single
/// `write_all` of the whole formatted line, so a URL is never split across two writes.
struct RedactingWriter<W>(W);

impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let line = redact_rpc_url(&String::from_utf8_lossy(buf));
        self.0.write_all(line.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn redact_url(msg: &str, raw: &str) -> String {
    // Only a value that parses as a URL can reach the HTTP client, and matching anything
    // shorter could mangle unrelated text.
    let Ok(url) = Url::parse(raw) else {
        return msg.to_owned();
    };
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let shown = format!(
        "{}://{}{port}/<redacted>",
        url.scheme(),
        url.host_str().unwrap_or("")
    );
    // The parsed form can differ from the raw one (a trailing `/`, a lowercased host), and
    // the client quotes the parsed form. Replace the longer first so neither leaves a tail,
    // through a placeholder so the second pass can't match inside the first's replacement
    // (`http://host:8545` is a prefix of `http://host:8545/<redacted>`).
    let (first, second) = if url.as_str().len() >= raw.len() {
        (url.as_str(), raw)
    } else {
        (raw, url.as_str())
    };
    const PLACEHOLDER: &str = "\u{1}";
    msg.replace(first, PLACEHOLDER)
        .replace(second, PLACEHOLDER)
        .replace(PLACEHOLDER, &shown)
}

/// A 32-byte transaction hash, with or without `0x`.
fn parse_tx_hash(hash: &str) -> Result<B256> {
    hex::const_decode_to_array(hash.as_bytes())
        .map(B256::from)
        .with_context(|| format!("`{hash}` is not a transaction hash"))
}

fn no_receipt(tx_hash: B256) -> anyhow::Error {
    anyhow::anyhow!(
        "no receipt for {tx_hash} on this RPC: check that RPC_URL is on the transaction's \
         network, or the transaction may still be pending"
    )
}

async fn execute_command(cli_args: CliArgs) -> Result<()> {
    let owned = cli_args
        .owned
        .clone()
        .map_err(anyhow::Error::msg)?
        .unwrap_or_default();
    match cli_args.command {
        Some(Commands::Transaction(hash)) => {
            let tx_hash = parse_tx_hash(&hash)?;
            let rpc_url = rpc_url_from_env()?;
            let provider = ProviderBuilder::new().connect_http(rpc_url.clone());

            // Get the receipt to find the block and gas used
            let receipt = provider
                .get_transaction_receipt(tx_hash)
                .await?
                .ok_or_else(|| no_receipt(tx_hash))?;
            // A contract creation has no existing contract to settle against (#32), as the
            // indexer's `SkipReason::ContractCreation` treats it.
            let Some(to) = receipt.to else {
                println!(
                    "{} {tx_hash} is a contract-creation transaction; Gas Killer settles calls \
                     to existing contracts, so there is nothing to analyze.",
                    "Skipped:".yellow(),
                );
                return Ok(());
            };
            let block_number = receipt
                .block_number
                .ok_or_else(|| anyhow::anyhow!("the receipt for {tx_hash} has no block number"))?;
            #[cfg(feature = "evmsketch")]
            let tx_index = receipt.transaction_index.ok_or_else(|| {
                anyhow::anyhow!("the receipt for {tx_hash} has no transaction index")
            })?;
            let gas_used = receipt.gas_used;
            let original_status = receipt.status();
            #[cfg(feature = "evmsketch")]
            let tx_sender = receipt.from;

            // Fetch the original tx so we can mirror its `msg.value` during
            // simulation. Pass-through contracts (deposit-then-forward, intent
            // settlers, swap routers) lose ETH otherwise and value-bearing
            // CALL state updates halt with OutOfFunds.
            #[cfg(feature = "evmsketch")]
            let tx = provider
                .get_transaction_by_hash(tx_hash)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "tx {tx_hash} present in receipt but missing from eth_getTransactionByHash"
                    )
                })?;
            // Its effective gas price too: contracts that check `tx.gasprice`
            // (Railgun's relay minimum) revert under the default of 0.
            #[cfg(feature = "evmsketch")]
            let original_tx = gas_analyzer_evmsketch::OriginalTx {
                value: tx.value(),
                gas_price: receipt.effective_gas_price,
            };

            if !owned.is_empty() {
                if cli_args.use_anvil {
                    anyhow::bail!("--owned runs on the EvmSketch backend; drop --anvil");
                }
                #[cfg(feature = "evmsketch")]
                return what_if::run(what_if::Inputs {
                    provider: &provider,
                    rpc_url: rpc_url.clone(),
                    tx_hash,
                    status: original_status,
                    root: to,
                    sender: tx_sender,
                    original: original_tx,
                    block_number,
                    tx_index,
                    gas_used,
                    owned: &owned,
                    debug: cli_args.debug,
                })
                .await;
                #[cfg(not(feature = "evmsketch"))]
                anyhow::bail!("--owned needs the evmsketch feature");
            }

            #[cfg(feature = "anvil")]
            if cli_args.use_anvil {
                println!("Using Anvil-based implementation...");

                use gas_analyzer_anvil::{GasKillerDefault, gas_estimate_tx};
                use gas_analyzer_core::compute_state_updates;
                use gas_analyzer_rpc::get_tx_trace;

                // Initialize GasKiller with Anvil
                let gk = GasKillerDefault::new(rpc_url.clone(), Some(block_number - 1))
                    .await
                    .context("failed to start the Anvil backend")?;

                // Get trace and compute state updates
                let trace = get_tx_trace(&provider, tx_hash, original_status).await?;
                let gas_analyzer_core::TraceExtract {
                    mut state_updates,
                    skipped_opcodes,
                    ..
                } = compute_state_updates(trace, Some(to))?;
                // A mined transaction's code can't be fetched as it ran: leave its code reads
                // unpinned, as the report below does.
                gas_analyzer_core::observe::drop_unresolved_code_sizes(&mut state_updates)?;

                // Print state updates
                println!("\n{}", "=== State Updates ===".green().bold());
                println!("Total state updates: {}", state_updates.len());
                for (i, update) in state_updates.iter().enumerate() {
                    println!("  {}: {:?}", i + 1, update);
                }
                if !skipped_opcodes.is_empty() {
                    println!(
                        "\n{}: {}",
                        "Skipped opcodes".yellow(),
                        skipped_opcodes.into_iter().collect::<Vec<_>>().join(", ")
                    );
                }

                // Get full gas estimate
                let report = gas_estimate_tx(provider, tx_hash, &gk).await?;

                // Print gas analysis
                use gas_analyzer_core::SignatureType;

                println!("\n{}", "=== Gas Analysis ===".blue().bold());
                println!("Transaction: {tx_hash}");
                println!(
                    "Block: {} ({})",
                    block_number,
                    receipt.block_hash.unwrap_or_default()
                );
                println!("Gas used: {}", gas_used);
                println!(
                    "GasKiller base estimate (before signature floor): {} {}",
                    report.gaskiller_base_gas_estimate,
                    "(measured via Anvil)".cyan()
                );
                // Report the total estimate and savings for each signature scheme, since
                // the Turetzky upper gas limit added to the base estimate differs per scheme.
                for (signature_type, gas_estimate, gas_savings, percent_savings) in [
                    (
                        SignatureType::Bls,
                        report.gaskiller_gas_estimate_bls,
                        report.gas_savings_bls,
                        report.percent_savings_bls,
                    ),
                    (
                        SignatureType::Schnorr,
                        report.gaskiller_gas_estimate_schnorr,
                        report.gas_savings_schnorr,
                        report.percent_savings_schnorr,
                    ),
                ] {
                    println!(
                        "\n{} (Turetzky upper gas limit: {})",
                        format!("[{}]", signature_type.label()).bold(),
                        signature_type.turetzky_upper_gas_limit()
                    );
                    println!("  GasKiller gas estimate: {}", gas_estimate);
                    println!("  Gas savings: {} ({:.2}%)", gas_savings, percent_savings);
                }
                if let Some(error) = &report.error_log {
                    let error = redact_rpc_url(error);
                    if cli_args.debug {
                        println!("{}: {}", "Error".red(), error);
                    } else {
                        println!(
                            "{}: {}",
                            "Error".red(),
                            error.split('\n').next().unwrap_or("Unknown error")
                        );
                    }
                }

                return Ok(());
            }

            #[cfg(not(feature = "anvil"))]
            if cli_args.use_anvil {
                anyhow::bail!("Anvil feature not enabled. Rebuild with --features anvil");
            }

            // Default: Use EvmSketch
            #[cfg(feature = "evmsketch")]
            {
                println!("Using EvmSketch implementation...");

                // Use shared trace function from rpc crate
                use gas_analyzer_rpc::compute_state_updates_from_tx;

                let state_updates_result = compute_state_updates_from_tx(
                    &provider,
                    tx_hash,
                    original_status,
                    Some(to),
                    block_number,
                )
                .await;

                let (extract, use_fallback) = match state_updates_result {
                    Ok(extract) => (extract, false),
                    Err(e) => {
                        if original_status {
                            // Transaction succeeded originally but trace extraction failed
                            // Fall back to heuristic estimation
                            println!(
                                    "{}",
                                    "Warning: Trace extraction failed, using fallback heuristic estimation"
                                        .yellow()
                                );
                            if cli_args.debug {
                                println!("   Reason: {}", redact_rpc_url(&format!("{e:?}")));
                            } else {
                                println!(
                                    "   Reason: {}",
                                    redact_rpc_url(&format!("{e}"))
                                        .split('\n')
                                        .next()
                                        .unwrap_or("Unknown error")
                                );
                            }

                            // Return an empty extraction and use fallback heuristic
                            (gas_analyzer_core::TraceExtract::default(), true)
                        } else {
                            // Transaction originally failed, so this is expected
                            let msg = format!(
                                "Cannot analyze failed transaction. Original transaction reverted.\n\
                                    Error: {}",
                                e
                            );
                            return Err(anyhow::Error::msg(msg));
                        }
                    }
                };

                // Get gas estimate using the state updates extracted from the actual trace
                use gas_analyzer_core::{
                    SignatureType, encode_state_updates_to_abi, estimate_gas_from_state_updates,
                };
                use gas_analyzer_evmsketch::GasKillerEvmSketchDefault;

                // Base estimate is the state-change execution cost only; the Turetzky
                // upper gas limit (which depends on the signature scheme) is added per
                // scheme when the estimate is reported.
                let (base_gas_estimate, is_heuristic) = if use_fallback
                    || extract.state_updates.is_empty()
                {
                    // Use heuristic estimation when trace extraction failed or no state updates
                    let gk = GasKillerEvmSketchDefault::builder(rpc_url.clone())
                        .at_block(BlockNumberOrTag::Number(block_number))
                        .build()
                        .await?;

                    // Try trace-based heuristic estimation
                    let fallback_estimate = match gk
                        .estimate_gas_from_trace(&provider, tx_hash, original_status)
                        .await
                    {
                        Ok(estimate) => {
                            println!(
                                "   Using trace-based heuristic (extracted operations from original transaction)"
                            );
                            estimate
                        }
                        Err(e) => {
                            let msg = format!(
                                "Cannot analyze transaction: Failed to extract operations from trace.\n\
                                 Error: {}\n\
                                 \n\
                                 Please ensure your RPC provider supports debug_traceTransaction.",
                                e
                            );
                            return Err(anyhow::Error::msg(msg));
                        }
                    };
                    (fallback_estimate, true)
                } else {
                    // Normal path: try measured gas estimation using extracted state updates
                    // Build EvmSketch for gas estimation (injecting StateChangeHandler contract)
                    let gk = GasKillerEvmSketchDefault::builder(rpc_url.clone())
                        .at_block(BlockNumberOrTag::Number(block_number))
                        .build()
                        .await?;

                    // Fetch preceding transactions for mid-block state accuracy.
                    // We fail hard here rather than falling back to block-N-1 state:
                    // a silent fallback can produce a confidently wrong gas number for
                    // any tx that depends on mid-block state.
                    let preceding_txs = gas_analyzer_rpc::get_preceding_transactions(
                        &provider,
                        block_number,
                        tx_index,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to fetch preceding transactions for block {block_number} \
                             (tx index {tx_index})"
                        )
                    })?;

                    if !preceding_txs.is_empty() {
                        println!(
                            "Replaying {} preceding transaction(s) for accurate mid-block state...",
                            preceding_txs.len()
                        );
                    }

                    // Try measured gas estimation with preceding tx replay. The replayed state
                    // is kept so `--debug` can trace a failed estimate without replaying again.
                    let (mid_block, estimate) =
                        match gk.mid_block_state(&preceding_txs, original_tx) {
                            Ok(mid_block) => {
                                let estimate = mid_block.estimate_state_changes_gas(
                                    to,
                                    tx_sender,
                                    &extract.state_updates,
                                );
                                (Some(mid_block), estimate)
                            }
                            Err(e) => (None, Err(e)),
                        };
                    match estimate {
                        Ok(gas) => (gas, false),
                        Err(e) => {
                            // Fall back to heuristic estimation
                            println!(
                                "{}",
                                "Warning: Measured gas estimation failed, using heuristic".yellow()
                            );
                            match gas_analyzer_evmsketch::reverting_context(&e) {
                                Some(ctx) => {
                                    println!(
                                        "   Reason: {} CALL #{} to {} reverted",
                                        "RevertingContext".red(),
                                        ctx.index,
                                        ctx.target,
                                    );
                                    print_transient_storage_hint(&extract.skipped_opcodes);
                                    if cli_args.debug {
                                        if !ctx.revertData.is_empty() {
                                            println!(
                                                "   Revert data: 0x{}",
                                                hex::encode(&ctx.revertData)
                                            );
                                        }
                                        println!(
                                            "   Call args:   0x{}",
                                            hex::encode(&ctx.callargs)
                                        );
                                        // A RevertingContext comes from the estimate, which
                                        // ran on the replayed state.
                                        if let Some(mid_block) = &mid_block {
                                            print_failed_call_trace(
                                                mid_block.trace_state_changes(
                                                    to,
                                                    tx_sender,
                                                    &extract.state_updates,
                                                ),
                                                &ctx,
                                            );
                                        }
                                    }
                                }
                                None => {
                                    if cli_args.debug {
                                        println!(
                                            "   Reason: {}",
                                            redact_rpc_url(&format!("{e:?}"))
                                        );
                                    } else {
                                        println!(
                                            "   Reason: {}",
                                            redact_rpc_url(&format!("{e}"))
                                                .split('\n')
                                                .next()
                                                .unwrap_or("Unknown error")
                                        );
                                    }
                                }
                            }
                            let heuristic = estimate_gas_from_state_updates(&extract);
                            (heuristic, true)
                        }
                    }
                };

                // Encode the state updates
                let _encoded = encode_state_updates_to_abi(&extract.state_updates);

                // Print state updates (debug only)
                if cli_args.debug {
                    println!("\n{}", "=== State Updates ===".green().bold());
                    println!("Total state updates: {}", extract.state_updates.len());
                    for (i, update) in extract.state_updates.iter().enumerate() {
                        println!("  {}: {:?}", i + 1, update);
                    }
                    if !extract.skipped_opcodes.is_empty() {
                        println!(
                            "\n{}: {}",
                            "Skipped opcodes".yellow(),
                            extract
                                .skipped_opcodes
                                .into_iter()
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                }

                // Print gas analysis
                println!("\n{}", "=== Gas Analysis ===".blue().bold());
                println!("Transaction: {tx_hash}");
                println!(
                    "Block: {} ({}) | Tx Index: {}",
                    block_number,
                    receipt.block_hash.unwrap_or_default(),
                    tx_index
                );
                println!("Gas used: {}", gas_used);
                let estimate_type = if use_fallback {
                    "(fallback heuristic - replay failed)".yellow()
                } else if is_heuristic {
                    "(heuristic - measured estimation failed)".yellow()
                } else {
                    "(measured via StateChangeHandler)".cyan()
                };
                println!(
                    "GasKiller base estimate (before signature floor): {} {}",
                    base_gas_estimate, estimate_type
                );
                if extract.reentered {
                    println!(
                        "{}",
                        "Note: a callee re-entered the target contract during execution. \
                         External-call gas includes the contract's own callback logic, so \
                         heuristic estimates may overshoot."
                            .yellow()
                    );
                }
                // Report the total estimate and savings for each signature scheme, since
                // the Turetzky upper gas limit added to the base estimate differs per scheme.
                for signature_type in SignatureType::ALL {
                    let (gas_estimate, gas_savings, percent_savings) =
                        signature_type.savings(base_gas_estimate, gas_used);
                    println!(
                        "\n{} (Turetzky upper gas limit: {})",
                        format!("[{}]", signature_type.label()).bold(),
                        signature_type.turetzky_upper_gas_limit()
                    );
                    println!("  GasKiller gas estimate: {}", gas_estimate);
                    println!("  Gas savings: {} ({:.2}%)", gas_savings, percent_savings);
                }
            }

            #[cfg(not(feature = "evmsketch"))]
            anyhow::bail!(
                "No execution backend available. Rebuild with --features evmsketch or --features anvil"
            );
        }

        Some(Commands::Opcodes(hash)) => {
            let tx_hash = parse_tx_hash(&hash)?;
            let provider = ProviderBuilder::new().connect_http(rpc_url_from_env()?);
            opcodes::run(&provider, tx_hash).await?;
        }

        // The request command (for simulating unexecuted transactions) has been removed; it
        // still parses so that old scripts get this message and a failing exit status.
        Some(Commands::Request(_file)) => anyhow::bail!(
            "The request command is no longer supported.\n\
             Use the transaction command to analyze existing transactions: cli t <tx_hash>"
        ),

        None if cli_args.unrecognized => {
            eprint!("{}", usage());
            anyhow::bail!("expected a command and its argument, such as `t <TX_HASH>`");
        }

        None => print!("{}", usage()),
    }
    Ok(())
}

fn usage() -> String {
    format!(
        "Gas Killer Analyzer\n\n\
         Usage:\n\n  \
         {} for accepted transactions\n  \
         {} alias for t <HASH> --debug\n  \
         {} opcode usage by category, and the gas Gas Killer can remove\n\
         \nFlags:\n\n  \
         {} Use Anvil-based implementation (requires --features anvil)\n  \
         {} Print full error details including RPC errors\n  \
         {} Price the transaction as a nested settlement in which these\n           \
         contracts, beside the root, had integrated the SDK\n\
         \nExamples:\n\n  \
         # Default (EvmSketch - Anvil-free):\n  \
         cargo run -- t <TX_HASH>\n\n  \
         # With Anvil (legacy, more accurate gas estimates):\n  \
         cargo run --features anvil -- --anvil t <TX_HASH>\n\n  \
         # What the root and C would have saved together as one nested tree:\n  \
         cargo run -- t <TX_HASH> --owned <C_ADDRESS>\n\n  \
         # Which opcodes the transaction spent its gas on:\n  \
         cargo run -- o <TX_HASH>\n",
        "t/tx <HASH>".bold(),
        "debug <HASH>".bold(),
        "o/opcodes <HASH>".bold(),
        "--anvil".bold(),
        "--debug".bold(),
        "--owned <ADDR,...>".bold(),
    )
}

/// `o <HASH>`: opcode usage by category, and how much of it a settlement keeps (#161).
mod opcodes {
    use alloy::primitives::FixedBytes;
    use alloy::rpc::types::trace::geth::{
        GethDebugTracingOptions, GethDefaultTracingOptions, GethTrace,
    };
    use alloy_provider::Provider;
    use alloy_provider::ext::DebugApi;
    use anyhow::{Result, anyhow};
    use colored::Colorize;
    use gas_analyzer_core::opcode_report::{Usage, opcode_report};

    pub async fn run<P: Provider + DebugApi>(provider: &P, tx_hash: FixedBytes<32>) -> Result<()> {
        let receipt = provider
            .get_transaction_receipt(tx_hash)
            .await?
            .ok_or_else(|| super::no_receipt(tx_hash))?;
        // Only opcodes, depth and gas are needed: no memory, stack or storage.
        let options = GethDebugTracingOptions {
            config: GethDefaultTracingOptions {
                disable_stack: Some(true),
                disable_storage: Some(true),
                enable_memory: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        let GethTrace::Default(trace) = provider.debug_trace_transaction(tx_hash, options).await?
        else {
            return Err(anyhow!("expected a struct-log trace"));
        };
        let report = opcode_report(&trace.struct_logs);
        let total = report.total();
        let share = |gas: u64| {
            if total.gas == 0 {
                0.0
            } else {
                gas as f64 * 100.0 / total.gas as f64
            }
        };

        println!("\n{}", "=== Opcode Usage ===".blue().bold());
        println!("Transaction: {tx_hash}");
        println!(
            "Gas used: {} ({} executing {} steps)",
            receipt.gas_used, total.gas, total.count
        );
        if !receipt.status() {
            println!("{}", "The transaction reverted.".yellow());
        }
        if trace.struct_logs.is_empty() {
            println!(
                "{}",
                "The trace has no steps: either no code ran, or the node does not record them \
                 (start anvil with --steps-tracing)."
                    .yellow()
            );
            return Ok(());
        }
        // `gasUsed` is after the refund; the steps are before it.
        let refund = trace
            .struct_logs
            .iter()
            .rev()
            .find_map(|step| step.refund_counter)
            .unwrap_or(0);
        if refund > 0 {
            println!(
                "Refund earned: {refund} (capped at a fifth of the gas used). `Gas used` is net \
                 of it; the rows below are before it."
            );
        }

        println!(
            "\n  {:<38} {:>9} {:>12} {:>7}  Opcodes",
            "Category", "Count", "Gas", "Share"
        );
        for category in &report.categories {
            let opcodes = category
                .opcodes
                .iter()
                .map(|(op, u)| format!("{op}x{}", u.count))
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                "  {:<38} {:>9} {:>12} {:>6.1}%  {opcodes}",
                category.category.label(),
                category.total.count,
                category.total.gas,
                share(category.total.gas)
            );
        }

        println!("\n{}", "Gas Killer view".bold());
        let line = |label: &str, u: Usage, note: &str| {
            println!(
                "  {label:<38} {:>9} {:>12} {:>6.1}%  {note}",
                u.count,
                u.gas,
                share(u.gas)
            )
        };
        line(
            "Kept",
            report.kept,
            "SSTORE, LOG, CALL and CREATE in the contract's own context",
        );
        line(
            "Replayed",
            report.replayed,
            "executed inside the calls the settlement makes again",
        );
        line(
            "Optimizable",
            report.optimizable,
            "reads, hashing and compute the settlement replaces",
        );
        println!(
            "\n  A quick signal, not an estimate: the settlement also pays for its payload and \
             signature check.\n  Run `t <HASH>` for the measured estimate."
        );
        Ok(())
    }
}

/// `t <HASH> --owned ...`: what a historical transaction would have cost settled as a nested
/// tree, had its root and the owned contracts integrated the SDK.
#[cfg(feature = "evmsketch")]
mod what_if {
    use alloy::primitives::{Address, FixedBytes};
    use alloy_eips::BlockNumberOrTag;
    use alloy_provider::Provider;
    use alloy_provider::ext::DebugApi;
    use anyhow::{Context as _, Result};
    use colored::Colorize;
    use gas_analyzer_core::SignatureType;
    use gas_analyzer_core::nested::{
        FrameTreeExtract, NESTING_COST_MODEL_V1, compute_frame_tree_hypothetical, unnested_owned,
    };
    use gas_analyzer_evmsketch::{GasKillerEvmSketchDefault, OriginalTx};
    use std::collections::BTreeSet;

    pub struct Inputs<'a, P> {
        pub provider: &'a P,
        pub rpc_url: url::Url,
        pub tx_hash: FixedBytes<32>,
        pub status: bool,
        pub root: Address,
        pub sender: Address,
        pub original: OriginalTx,
        pub block_number: u64,
        pub tx_index: u64,
        pub gas_used: u64,
        pub owned: &'a [Address],
        /// Trace the CALL behind a failed estimate.
        pub debug: bool,
    }

    pub async fn run<P: Provider + DebugApi>(inputs: Inputs<'_, P>) -> Result<()> {
        let Inputs {
            provider,
            rpc_url,
            tx_hash,
            status,
            root,
            sender,
            original,
            block_number,
            tx_index,
            gas_used,
            owned,
            debug,
        } = inputs;
        let owned: BTreeSet<Address> = owned.iter().copied().filter(|a| *a != root).collect();
        let cost = NESTING_COST_MODEL_V1;

        let trace = gas_analyzer_rpc::get_tx_trace(provider, tx_hash, status).await?;
        // Root-only and nested are split from the same trace by the same walker, so the
        // difference between them is the nesting alone.
        let flat = compute_frame_tree_hypothetical(trace.clone(), root, &BTreeSet::new(), &cost)?;
        let nested = compute_frame_tree_hypothetical(trace, root, &owned, &cost)?;

        let gk = GasKillerEvmSketchDefault::builder(rpc_url)
            .at_block(BlockNumberOrTag::Number(block_number))
            .build()
            .await?;
        let preceding =
            gas_analyzer_rpc::get_preceding_transactions(provider, block_number, tx_index)
                .await
                .with_context(|| {
                    format!(
                        "Failed to fetch preceding transactions for block {block_number} \
                         (tx index {tx_index})"
                    )
                })?;
        // Replayed once: both trees, and a traced re-run of a failed one, start from this state.
        let mid_block = gk.mid_block_state(&preceding, original)?;
        let estimate = |tree: &FrameTreeExtract| {
            let frames = tree.frames.as_slice();
            mid_block
                .estimate_frame_tree_gas(frames, sender, &cost)
                .inspect_err(|e| {
                    let Some(ctx) = gas_analyzer_evmsketch::reverting_context(e) else {
                        return;
                    };
                    super::print_transient_storage_hint(&tree.skipped_opcodes);
                    if !debug {
                        return;
                    }
                    println!(
                        "{}: CALL #{} to {} reverted",
                        "RevertingContext".red(),
                        ctx.index,
                        ctx.target
                    );
                    let arena = mid_block
                        .trace_frame_tree_failure(frames, sender)
                        .ok_or_else(|| anyhow::anyhow!("no piece failed in the traced re-run"));
                    super::print_failed_call_trace(arena, &ctx);
                })
        };
        let flat_gas = estimate(&flat)?;
        let nested_gas = estimate(&nested)?;

        println!("\n{}", "=== Nested Settlement What-If ===".blue().bold());
        println!("Transaction: {tx_hash}");
        println!("Block: {block_number} | Tx Index: {tx_index}");
        println!("Gas used: {gas_used}");
        println!("Root (tx.to): {root}");
        println!(
            "Owned: {}",
            if owned.is_empty() {
                "none beside the root".to_owned()
            } else {
                owned
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );

        println!("\n{}", "Frames".bold());
        for (i, (frame, gas)) in nested.frames.iter().zip(&nested_gas.frame_gas).enumerate() {
            let role = if i == 0 {
                "root".to_owned()
            } else {
                format!("called by {}", frame.caller)
            };
            println!(
                "  #{i} {} ({role}): {} ops, {} gas measured",
                frame.target,
                frame.updates.len(),
                gas
            );
        }
        for (contract, reason) in unnested_owned(&owned, &nested.frames) {
            println!(
                "  {} {contract}: {}",
                "not nested".yellow(),
                reason.describe()
            );
        }

        println!(
            "\nRoot-only program: {} gas | Nested tree: {} gas (incl. {} per nested frame)",
            flat_gas.total, nested_gas.total, cost.frame_overhead_gas
        );
        for signature_type in SignatureType::ALL {
            let (flat_total, flat_savings, flat_pct) =
                signature_type.savings(flat_gas.total, gas_used);
            let (nested_total, nested_savings, nested_pct) =
                signature_type.savings(nested_gas.total, gas_used);
            println!(
                "\n{} (Turetzky upper gas limit: {})",
                format!("[{}]", signature_type.label()).bold(),
                signature_type.turetzky_upper_gas_limit()
            );
            println!("  Root only:   {flat_total} gas, saves {flat_savings} ({flat_pct:.2}%)");
            println!(
                "  Nested tree: {nested_total} gas, saves {nested_savings} ({nested_pct:.2}%)"
            );
        }
        println!(
            "\n{}",
            "Frames run in execution order on one state, so each sees everything that ran before it; \
             the cost model's fixed overhead stands in for the per-frame proof and witness cost."
                .dimmed()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0x08123c1873f0d9abdda394fdb54ef5b38a6abdf4a322f371923d301c75c3eb61";
    const ADDR: &str = "0xFA7093CDD9EE6932B4eb2c9e1cde7CE00B1FA4b9";

    fn owned(args: &[&str]) -> Result<Option<usize>, String> {
        let args: Vec<String> = ["cli"].iter().chain(args).map(|a| a.to_string()).collect();
        parse_args_from(&args)
            .owned
            .map(|o| o.map(|list| list.len()))
    }

    #[test]
    fn owned_takes_a_list_in_either_form() {
        assert_eq!(owned(&["t", HASH]), Ok(None));
        assert_eq!(owned(&["t", HASH, "--owned", ADDR]), Ok(Some(1)));
        assert_eq!(
            owned(&["--owned", &format!("{ADDR},{ADDR}"), "t", HASH]),
            Ok(Some(2))
        );
        assert_eq!(owned(&["t", HASH, &format!("--owned={ADDR}")]), Ok(Some(1)));
        assert_eq!(owned(&["d", HASH, "--owned", ADDR]), Ok(Some(1)));
    }

    #[test]
    fn owned_without_addresses_is_an_error() {
        for args in [
            &["t", HASH, "--owned"][..],
            &["t", HASH, "--owned="],
            &["t", HASH, "--owned", ","],
            &["t", HASH, "--owned", "--debug"],
        ] {
            assert!(
                owned(args).unwrap_err().contains("at least one"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn tx_hash_parses_with_or_without_0x() {
        assert!(parse_tx_hash(HASH).is_ok());
        assert_eq!(
            parse_tx_hash(HASH).unwrap(),
            parse_tx_hash(HASH.trim_start_matches("0x")).unwrap()
        );
    }

    #[test]
    fn a_bad_tx_hash_is_an_error() {
        for bad in [
            "",
            "0x",
            "0x1234",
            &HASH[..HASH.len() - 1],
            &format!("{HASH}00"),
        ] {
            let err = parse_tx_hash(bad).unwrap_err().to_string();
            assert!(err.contains("is not a transaction hash"), "{bad}: {err}");
        }
        let zz = format!("0x{}", "zz".repeat(32));
        assert!(parse_tx_hash(&zz).is_err());
    }

    #[test]
    fn opcodes_takes_a_hash() {
        let args: Vec<String> = ["cli", "o", HASH].iter().map(|a| a.to_string()).collect();
        assert!(matches!(
            parse_args_from(&args).command,
            Some(Commands::Opcodes(h)) if h == HASH
        ));
    }

    #[test]
    fn owned_is_rejected_where_it_does_nothing() {
        assert!(
            owned(&["r", "req.json", "--owned", ADDR])
                .unwrap_err()
                .contains("only applies")
        );
        assert!(
            owned(&["--owned", ADDR])
                .unwrap_err()
                .contains("only applies")
        );
    }

    fn unrecognized(args: &[&str]) -> bool {
        let args: Vec<String> = ["cli"].iter().chain(args).map(|a| a.to_string()).collect();
        parse_args_from(&args).unrecognized
    }

    #[test]
    fn an_incomplete_or_unknown_command_is_unrecognized() {
        assert!(!unrecognized(&[]));
        assert!(!unrecognized(&["--debug"]));
        assert!(!unrecognized(&["t", HASH]));
        assert!(unrecognized(&["t"]));
        assert!(unrecognized(&["tx", "--debug"]));
        assert!(unrecognized(&["x", HASH]));
    }

    #[test]
    fn the_rpc_url_is_redacted_from_messages() {
        let raw = "https://eth-mainnet.g.alchemy.com/v2/SECRET";
        let msg = format!("error sending request for url ({raw}): connection refused");
        let out = redact_url(&msg, raw);
        assert!(!out.contains("SECRET"), "{out}");
        assert!(
            out.contains("https://eth-mainnet.g.alchemy.com/<redacted>"),
            "{out}"
        );

        // The client quotes the parsed form, which adds a `/` to a bare host with a key in
        // the query, and keeps the port.
        let raw = "http://Node.example:8545?key=SECRET";
        let parsed = Url::parse(raw).unwrap();
        let out = redact_url(&format!("url ({parsed})"), raw);
        assert_eq!(out, "url (http://node.example:8545/<redacted>)");

        // A bare host is a prefix of its own redacted form; it is redacted once.
        let raw = "http://127.0.0.1:8545";
        let parsed = Url::parse(raw).unwrap();
        let out = redact_url(&format!("url ({parsed}), raw {raw}"), raw);
        assert_eq!(
            out,
            "url (http://127.0.0.1:8545/<redacted>), raw http://127.0.0.1:8545/<redacted>"
        );

        assert_eq!(redact_url("unchanged", "not a url"), "unchanged");
    }

    #[test]
    fn owned_with_a_bad_address_is_an_error() {
        assert!(
            owned(&["t", HASH, "--owned", "0x12"])
                .unwrap_err()
                .contains("not an address")
        );
    }
}
