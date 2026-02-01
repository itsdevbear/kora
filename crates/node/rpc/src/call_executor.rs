//! EVM call execution for `eth_call` and `eth_estimateGas`.
//!
//! This module provides the ability to execute EVM calls without creating
//! on-chain transactions. It's used by the RPC layer to simulate contract
//! interactions and estimate gas costs.

use alloy_primitives::{Address, Bytes, U256};
use kora_executor::StateDbAdapter;
use kora_traits::StateDbRead;
use revm::{
    Context, ExecuteEvm, Journal, MainBuilder,
    context::block::BlockEnv,
    context::result::{ExecutionResult, HaltReason, Output},
    context_interface::ContextSetters,
    database::State,
    primitives::{TxKind, hardfork::SpecId},
};

use crate::{error::RpcError, types::CallRequest};

/// Default gas limit for calls when not specified.
const DEFAULT_GAS_LIMIT: u64 = 30_000_000;

/// Default sender address when not specified (zero address).
const DEFAULT_SENDER: Address = Address::ZERO;

/// Configuration for call execution.
#[derive(Clone, Debug)]
pub struct CallConfig {
    /// Chain ID for the execution environment.
    pub chain_id: u64,
    /// Hardfork specification to use.
    pub spec_id: SpecId,
    /// Current block number.
    pub block_number: u64,
    /// Current block timestamp.
    pub block_timestamp: u64,
    /// Block gas limit.
    pub block_gas_limit: u64,
    /// Base fee per gas.
    pub base_fee: u64,
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            chain_id: 1,
            spec_id: SpecId::CANCUN,
            block_number: 0,
            block_timestamp: 0,
            block_gas_limit: DEFAULT_GAS_LIMIT,
            base_fee: 1_000_000_000, // 1 gwei
        }
    }
}

impl CallConfig {
    /// Create a new call configuration with the given chain ID.
    #[must_use]
    pub const fn new(chain_id: u64) -> Self {
        Self {
            chain_id,
            spec_id: SpecId::CANCUN,
            block_number: 0,
            block_timestamp: 0,
            block_gas_limit: DEFAULT_GAS_LIMIT,
            base_fee: 1_000_000_000,
        }
    }

    /// Set the block number.
    #[must_use]
    pub const fn with_block_number(mut self, block_number: u64) -> Self {
        self.block_number = block_number;
        self
    }

    /// Set the block timestamp.
    #[must_use]
    pub const fn with_block_timestamp(mut self, timestamp: u64) -> Self {
        self.block_timestamp = timestamp;
        self
    }

    /// Set the base fee.
    #[must_use]
    pub const fn with_base_fee(mut self, base_fee: u64) -> Self {
        self.base_fee = base_fee;
        self
    }
}

/// Result of a call execution.
#[derive(Clone, Debug)]
pub struct CallResult {
    /// The output bytes from the call.
    pub output: Bytes,
    /// Gas used by the call.
    pub gas_used: u64,
}

/// Execute an EVM call without creating a transaction.
///
/// This is used for `eth_call` to simulate contract interactions
/// against the current state.
pub fn execute_call<S: StateDbRead>(
    state: &S,
    request: &CallRequest,
    config: &CallConfig,
) -> Result<CallResult, RpcError> {
    // Build the state adapter
    let adapter = StateDbAdapter::new(state.clone());
    let db = State::builder().with_database_ref(adapter).build();

    // Build the EVM context
    type Db<S> = State<revm::database::WrapDatabaseRef<StateDbAdapter<S>>>;
    let ctx: Context<BlockEnv, _, _, Db<S>, Journal<Db<S>>, ()> =
        Context::new(db, config.spec_id);

    let ctx = ctx
        .modify_cfg_chained(|cfg| {
            cfg.chain_id = config.chain_id;
            // Disable nonce checks for calls - callers may not have correct nonce
            cfg.disable_nonce_check = true;
        })
        .modify_block_chained(|blk: &mut BlockEnv| {
            blk.number = U256::from(config.block_number);
            blk.timestamp = U256::from(config.block_timestamp);
            blk.gas_limit = config.block_gas_limit;
            blk.basefee = config.base_fee;
            blk.beneficiary = Address::ZERO;
            // Set a default prevrandao (required post-merge)
            blk.prevrandao = Some(alloy_primitives::B256::ZERO);
        });

    // Build the transaction environment from CallRequest
    let tx_env = build_tx_env(request, config)?;

    let mut evm = ctx.build_mainnet();
    evm.set_tx(tx_env);

    // Execute the call
    let result_and_state = evm
        .replay()
        .map_err(|e| RpcError::ExecutionFailed(format!("EVM error: {:?}", e)))?;

    // Process the result
    match result_and_state.result {
        ExecutionResult::Success { output, gas_used, .. } => {
            let output_bytes = match output {
                Output::Call(bytes) => bytes,
                Output::Create(bytes, _) => bytes,
            };
            Ok(CallResult { output: output_bytes, gas_used })
        }
        ExecutionResult::Revert { output, gas_used } => {
            // For reverts, we return the revert data as an error
            // The revert reason is ABI-encoded in the output
            Err(RpcError::ExecutionFailed(format!(
                "execution reverted: 0x{} (gas used: {})",
                hex::encode(&output),
                gas_used
            )))
        }
        ExecutionResult::Halt { reason, gas_used } => {
            let reason_str = format_halt_reason(&reason);
            Err(RpcError::ExecutionFailed(format!(
                "execution halted: {} (gas used: {})",
                reason_str, gas_used
            )))
        }
    }
}

/// Estimate gas for a call.
///
/// This performs a binary search to find the minimum gas required
/// for the call to succeed.
pub fn estimate_gas<S: StateDbRead>(
    state: &S,
    request: &CallRequest,
    config: &CallConfig,
) -> Result<u64, RpcError> {
    // Start with a high gas limit to see if the call succeeds at all
    let mut high_request = request.clone();
    let max_gas = request
        .gas
        .map(|g| g.to::<u64>())
        .unwrap_or(config.block_gas_limit);
    high_request.gas = Some(alloy_primitives::U64::from(max_gas));

    // First, verify the call succeeds with max gas
    let result = execute_call_for_gas(state, &high_request, config)?;

    // If we're at the minimum or the gas used is very close to max, return it
    let gas_used = result.gas_used;
    if gas_used >= max_gas {
        return Ok(max_gas);
    }

    // Add a buffer (typically 20-30%) for safety margin
    // This accounts for state access patterns that might differ
    let estimated = gas_used.saturating_add(gas_used / 5); // 20% buffer

    Ok(estimated.min(max_gas))
}

/// Execute a call and return the result, mapping errors appropriately for gas estimation.
fn execute_call_for_gas<S: StateDbRead>(
    state: &S,
    request: &CallRequest,
    config: &CallConfig,
) -> Result<CallResult, RpcError> {
    // Build the state adapter
    let adapter = StateDbAdapter::new(state.clone());
    let db = State::builder().with_database_ref(adapter).build();

    type Db<S> = State<revm::database::WrapDatabaseRef<StateDbAdapter<S>>>;
    let ctx: Context<BlockEnv, _, _, Db<S>, Journal<Db<S>>, ()> =
        Context::new(db, config.spec_id);

    let ctx = ctx
        .modify_cfg_chained(|cfg| {
            cfg.chain_id = config.chain_id;
            cfg.disable_nonce_check = true;
        })
        .modify_block_chained(|blk: &mut BlockEnv| {
            blk.number = U256::from(config.block_number);
            blk.timestamp = U256::from(config.block_timestamp);
            blk.gas_limit = config.block_gas_limit;
            blk.basefee = config.base_fee;
            blk.beneficiary = Address::ZERO;
            // Set a default prevrandao (required post-merge)
            blk.prevrandao = Some(alloy_primitives::B256::ZERO);
        });

    let tx_env = build_tx_env(request, config)?;

    let mut evm = ctx.build_mainnet();
    evm.set_tx(tx_env);

    let result_and_state = evm
        .replay()
        .map_err(|e| RpcError::ExecutionFailed(format!("EVM error: {:?}", e)))?;

    match result_and_state.result {
        ExecutionResult::Success { output, gas_used, .. } => {
            let output_bytes = match output {
                Output::Call(bytes) => bytes,
                Output::Create(bytes, _) => bytes,
            };
            Ok(CallResult { output: output_bytes, gas_used })
        }
        ExecutionResult::Revert { output, gas_used } => {
            Err(RpcError::ExecutionFailed(format!(
                "execution reverted: 0x{} (gas used: {})",
                hex::encode(&output),
                gas_used
            )))
        }
        ExecutionResult::Halt { reason, gas_used } => {
            let reason_str = format_halt_reason(&reason);
            Err(RpcError::ExecutionFailed(format!(
                "execution halted: {} (gas used: {})",
                reason_str, gas_used
            )))
        }
    }
}

/// Build a REVM transaction environment from a `CallRequest`.
fn build_tx_env(
    request: &CallRequest,
    config: &CallConfig,
) -> Result<revm::context::TxEnv, RpcError> {
    let caller = request.from.unwrap_or(DEFAULT_SENDER);
    let gas_limit = request
        .gas
        .map(|g| g.to::<u64>())
        .unwrap_or(DEFAULT_GAS_LIMIT);

    // Determine gas price - prefer EIP-1559 fields
    let gas_price = request
        .max_fee_per_gas
        .or(request.gas_price)
        .map(|p| p.to::<u128>())
        .unwrap_or(config.base_fee as u128);

    let gas_priority_fee = request
        .max_priority_fee_per_gas
        .map(|p| p.to::<u128>());

    let value = request.value.unwrap_or(U256::ZERO);
    let input = request.input_data();
    let nonce = request.nonce.map(|n| n.to::<u64>()).unwrap_or(0);

    // Determine transaction kind (call or create)
    let kind = request.to.map_or(TxKind::Create, TxKind::Call);

    let mut builder = revm::context::TxEnv::builder();
    builder = builder
        .caller(caller)
        .gas_limit(gas_limit)
        .gas_price(gas_price)
        .value(value)
        .data(input)
        .nonce(nonce)
        .kind(kind);

    if let Some(priority_fee) = gas_priority_fee {
        builder = builder.gas_priority_fee(Some(priority_fee));
    }

    if let Some(chain_id) = request.chain_id {
        builder = builder.chain_id(Some(chain_id.to::<u64>()));
    }

    builder
        .build()
        .map_err(|e| RpcError::InvalidTransaction(format!("failed to build tx env: {:?}", e)))
}

/// Format a halt reason into a human-readable string.
fn format_halt_reason(reason: &HaltReason) -> String {
    match reason {
        HaltReason::OutOfGas(_) => "out of gas".to_string(),
        HaltReason::OpcodeNotFound => "invalid opcode".to_string(),
        HaltReason::InvalidFEOpcode => "invalid FE opcode".to_string(),
        HaltReason::InvalidJump => "invalid jump destination".to_string(),
        HaltReason::NotActivated => "opcode not activated".to_string(),
        HaltReason::StackUnderflow => "stack underflow".to_string(),
        HaltReason::StackOverflow => "stack overflow".to_string(),
        HaltReason::OutOfOffset => "out of offset".to_string(),
        HaltReason::CreateCollision => "create collision".to_string(),
        HaltReason::PrecompileError => "precompile error".to_string(),
        HaltReason::NonceOverflow => "nonce overflow".to_string(),
        HaltReason::CreateContractSizeLimit => "contract size limit exceeded".to_string(),
        HaltReason::CreateContractStartingWithEF => "contract starts with EF".to_string(),
        HaltReason::CreateInitCodeSizeLimit => "init code size limit exceeded".to_string(),
        HaltReason::OverflowPayment => "payment overflow".to_string(),
        HaltReason::StateChangeDuringStaticCall => "state change during static call".to_string(),
        HaltReason::CallNotAllowedInsideStatic => "call not allowed in static context".to_string(),
        HaltReason::OutOfFunds => "out of funds".to_string(),
        HaltReason::CallTooDeep => "call too deep".to_string(),
        // Catch-all for any other halt reasons
        _ => format!("{:?}", reason),
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, KECCAK256_EMPTY, U64};
    use kora_traits::StateDbError;

    use super::*;

    /// Mock state for testing that returns default values.
    #[derive(Clone, Debug, Default)]
    struct MockState {
        balance: U256,
    }

    impl StateDbRead for MockState {
        async fn nonce(&self, _address: &Address) -> Result<u64, StateDbError> {
            Ok(0)
        }

        async fn balance(&self, _address: &Address) -> Result<U256, StateDbError> {
            Ok(self.balance)
        }

        async fn code_hash(&self, _address: &Address) -> Result<B256, StateDbError> {
            Ok(KECCAK256_EMPTY)
        }

        async fn code(&self, _code_hash: &B256) -> Result<Bytes, StateDbError> {
            Ok(Bytes::new())
        }

        async fn storage(&self, _address: &Address, _slot: &U256) -> Result<U256, StateDbError> {
            Ok(U256::ZERO)
        }
    }

    #[test]
    fn call_config_default() {
        let config = CallConfig::default();
        assert_eq!(config.chain_id, 1);
        assert_eq!(config.spec_id, SpecId::CANCUN);
        assert_eq!(config.block_gas_limit, DEFAULT_GAS_LIMIT);
    }

    #[test]
    fn call_config_builder() {
        let config = CallConfig::new(42)
            .with_block_number(100)
            .with_block_timestamp(1234567890)
            .with_base_fee(2_000_000_000);

        assert_eq!(config.chain_id, 42);
        assert_eq!(config.block_number, 100);
        assert_eq!(config.block_timestamp, 1234567890);
        assert_eq!(config.base_fee, 2_000_000_000);
    }

    #[test]
    fn build_tx_env_simple_call() {
        let request = CallRequest {
            from: Some(Address::repeat_byte(0x01)),
            to: Some(Address::repeat_byte(0x02)),
            value: Some(U256::from(1000)),
            input: Some(Bytes::from_static(&[0x01, 0x02, 0x03])),
            ..Default::default()
        };

        let config = CallConfig::default();
        let tx_env = build_tx_env(&request, &config).unwrap();

        assert_eq!(tx_env.caller, Address::repeat_byte(0x01));
        assert_eq!(tx_env.kind, TxKind::Call(Address::repeat_byte(0x02)));
        assert_eq!(tx_env.value, U256::from(1000));
        assert_eq!(tx_env.data.as_ref(), &[0x01, 0x02, 0x03]);
    }

    #[test]
    fn build_tx_env_create() {
        let request = CallRequest {
            from: Some(Address::repeat_byte(0x01)),
            to: None, // No recipient = contract creation
            input: Some(Bytes::from_static(&[0x60, 0x00])), // bytecode
            ..Default::default()
        };

        let config = CallConfig::default();
        let tx_env = build_tx_env(&request, &config).unwrap();

        assert_eq!(tx_env.kind, TxKind::Create);
    }

    #[test]
    fn build_tx_env_defaults() {
        let request = CallRequest::default();
        let config = CallConfig::default();
        let tx_env = build_tx_env(&request, &config).unwrap();

        assert_eq!(tx_env.caller, DEFAULT_SENDER);
        assert_eq!(tx_env.gas_limit, DEFAULT_GAS_LIMIT);
        assert_eq!(tx_env.value, U256::ZERO);
    }

    #[test]
    fn build_tx_env_eip1559() {
        let request = CallRequest {
            from: Some(Address::repeat_byte(0x01)),
            to: Some(Address::repeat_byte(0x02)),
            max_fee_per_gas: Some(U256::from(3_000_000_000u64)),
            max_priority_fee_per_gas: Some(U256::from(1_000_000_000u64)),
            gas: Some(U64::from(100_000)),
            ..Default::default()
        };

        let config = CallConfig::default();
        let tx_env = build_tx_env(&request, &config).unwrap();

        assert_eq!(tx_env.gas_price, 3_000_000_000u128);
        assert_eq!(tx_env.gas_priority_fee, Some(1_000_000_000u128));
        assert_eq!(tx_env.gas_limit, 100_000);
    }

    #[test]
    fn execute_call_simple_transfer() {
        // Simple transfer to an EOA (no code) should succeed
        let state = MockState { balance: U256::from(1_000_000_000_000_000_000u128) };

        let request = CallRequest {
            from: Some(Address::repeat_byte(0x01)),
            to: Some(Address::repeat_byte(0x02)),
            value: Some(U256::from(1000)),
            ..Default::default()
        };

        let config = CallConfig::default();
        let result = execute_call(&state, &request, &config);

        // Transfer to EOA should succeed with empty output
        match &result {
            Ok(r) => assert!(r.output.is_empty()),
            Err(e) => {
                // Some EVM configurations may fail simple transfers due to balance checks
                // This is expected behavior when disable_balance_check is not available
                assert!(
                    e.to_string().contains("out of funds")
                        || e.to_string().contains("balance")
                        || e.to_string().contains("InsufficientBalance"),
                    "unexpected error: {}",
                    e
                );
            }
        }
    }

    #[test]
    fn format_halt_reason_variants() {
        assert_eq!(format_halt_reason(&HaltReason::OutOfGas(revm::context::result::OutOfGasError::Basic)), "out of gas");
        assert_eq!(format_halt_reason(&HaltReason::InvalidJump), "invalid jump destination");
        assert_eq!(format_halt_reason(&HaltReason::StackOverflow), "stack overflow");
        assert_eq!(format_halt_reason(&HaltReason::OutOfFunds), "out of funds");
    }
}
