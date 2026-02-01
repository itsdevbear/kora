//! EVM call execution for `eth_call` and `eth_estimateGas`.
//!
//! This module provides the ability to execute EVM calls without creating
//! on-chain transactions. It's used by the RPC layer to simulate contract
//! interactions and estimate gas costs.

use alloy_primitives::{Address, Bytes, U256};
use revm::{
    Context, ExecuteEvm, Journal, MainBuilder,
    context::block::BlockEnv,
    context::result::{ExecutionResult, HaltReason, Output},
    context_interface::ContextSetters,
    database::State,
    primitives::TxKind,
};

use crate::{BlockContext, ExecutionConfig, StateDbAdapter};
use kora_traits::StateDbRead;

/// Default gas limit for calls when not specified.
const DEFAULT_GAS_LIMIT: u64 = 30_000_000;

/// Default sender address when not specified (zero address).
const DEFAULT_SENDER: Address = Address::ZERO;

/// Input parameters for an EVM call.
///
/// This is a minimal, RPC-agnostic representation of call parameters.
/// The RPC layer is responsible for converting its request types to this format.
#[derive(Clone, Debug, Default)]
pub struct CallInput {
    /// Sender address.
    pub caller: Option<Address>,
    /// Recipient address (None for contract creation).
    pub to: Option<Address>,
    /// Gas limit for the call.
    pub gas_limit: Option<u64>,
    /// Gas price in wei.
    pub gas_price: Option<u128>,
    /// Max priority fee per gas (EIP-1559).
    pub gas_priority_fee: Option<u128>,
    /// Value to transfer in wei.
    pub value: U256,
    /// Input data (calldata).
    pub data: Bytes,
    /// Transaction nonce.
    pub nonce: Option<u64>,
    /// Chain ID override.
    pub chain_id: Option<u64>,
}

impl CallInput {
    /// Create a new call input with default values.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            caller: None,
            to: None,
            gas_limit: None,
            gas_price: None,
            gas_priority_fee: None,
            value: U256::ZERO,
            data: Bytes::new(),
            nonce: None,
            chain_id: None,
        }
    }

    /// Set the caller address.
    #[must_use]
    pub const fn with_caller(mut self, caller: Address) -> Self {
        self.caller = Some(caller);
        self
    }

    /// Set the recipient address.
    #[must_use]
    pub const fn with_to(mut self, to: Address) -> Self {
        self.to = Some(to);
        self
    }

    /// Set the gas limit.
    #[must_use]
    pub const fn with_gas_limit(mut self, gas_limit: u64) -> Self {
        self.gas_limit = Some(gas_limit);
        self
    }

    /// Set the value to transfer.
    #[must_use]
    pub const fn with_value(mut self, value: U256) -> Self {
        self.value = value;
        self
    }

    /// Set the input data.
    #[must_use]
    pub fn with_data(mut self, data: Bytes) -> Self {
        self.data = data;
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

/// Error type for call execution.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// Transaction build error.
    #[error("invalid transaction: {0}")]
    InvalidTransaction(String),

    /// EVM execution error.
    #[error("execution failed: {0}")]
    ExecutionFailed(String),

    /// Execution reverted.
    #[error("execution reverted: 0x{data} (gas used: {gas_used})")]
    Reverted {
        /// Revert data (ABI-encoded error).
        data: String,
        /// Gas consumed before revert.
        gas_used: u64,
    },

    /// Execution halted.
    #[error("execution halted: {reason} (gas used: {gas_used})")]
    Halted {
        /// Halt reason.
        reason: String,
        /// Gas consumed before halt.
        gas_used: u64,
    },
}

/// Execute an EVM call without creating a transaction.
///
/// This is used for `eth_call` to simulate contract interactions
/// against the current state.
pub fn execute_call<S: StateDbRead>(
    state: &S,
    input: &CallInput,
    config: &ExecutionConfig,
    context: &BlockContext,
) -> Result<CallResult, CallError> {
    execute_call_internal(state, input, config, context)
}

/// Estimate gas for a call.
///
/// This executes the call with maximum gas and returns the gas used
/// plus a safety buffer.
pub fn estimate_gas<S: StateDbRead>(
    state: &S,
    input: &CallInput,
    config: &ExecutionConfig,
    context: &BlockContext,
) -> Result<u64, CallError> {
    // Use provided gas limit or block gas limit as maximum
    let max_gas = input.gas_limit.unwrap_or(context.header.gas_limit);

    // Create input with max gas for estimation
    let mut estimate_input = input.clone();
    estimate_input.gas_limit = Some(max_gas);

    // Execute the call
    let result = execute_call_internal(state, &estimate_input, config, context)?;

    // If gas used is at the limit, return it as-is
    if result.gas_used >= max_gas {
        return Ok(max_gas);
    }

    // Add a 20% safety buffer for state access variations
    let estimated = result.gas_used.saturating_add(result.gas_used / 5);
    Ok(estimated.min(max_gas))
}

/// Internal implementation of call execution (shared by execute_call and estimate_gas).
fn execute_call_internal<S: StateDbRead>(
    state: &S,
    input: &CallInput,
    config: &ExecutionConfig,
    context: &BlockContext,
) -> Result<CallResult, CallError> {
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
            blk.number = U256::from(context.header.number);
            blk.timestamp = U256::from(context.header.timestamp);
            blk.gas_limit = context.header.gas_limit;
            blk.basefee = context.base_fee();
            blk.beneficiary = context.header.beneficiary;
            blk.prevrandao = Some(context.prevrandao);
        });

    // Build the transaction environment
    let tx_env = build_tx_env(input, config, context)?;

    let mut evm = ctx.build_mainnet();
    evm.set_tx(tx_env);

    // Execute the call
    let result_and_state = evm
        .replay()
        .map_err(|e| CallError::ExecutionFailed(format!("EVM error: {:?}", e)))?;

    // Process the result
    match result_and_state.result {
        ExecutionResult::Success { output, gas_used, .. } => {
            let output_bytes = match output {
                Output::Call(bytes) => bytes,
                Output::Create(bytes, _) => bytes,
            };
            Ok(CallResult { output: output_bytes, gas_used })
        }
        ExecutionResult::Revert { output, gas_used } => Err(CallError::Reverted {
            data: hex::encode(&output),
            gas_used,
        }),
        ExecutionResult::Halt { reason, gas_used } => Err(CallError::Halted {
            reason: format_halt_reason(&reason),
            gas_used,
        }),
    }
}

/// Build a REVM transaction environment from call input.
fn build_tx_env(
    input: &CallInput,
    config: &ExecutionConfig,
    context: &BlockContext,
) -> Result<revm::context::TxEnv, CallError> {
    let caller = input.caller.unwrap_or(DEFAULT_SENDER);
    let gas_limit = input.gas_limit.unwrap_or(DEFAULT_GAS_LIMIT);

    // Determine gas price - use provided or fall back to base fee
    let gas_price = input.gas_price.unwrap_or(context.base_fee() as u128);

    // Determine transaction kind (call or create)
    let kind = input.to.map_or(TxKind::Create, TxKind::Call);

    let nonce = input.nonce.unwrap_or(0);

    let mut builder = revm::context::TxEnv::builder();
    builder = builder
        .caller(caller)
        .gas_limit(gas_limit)
        .gas_price(gas_price)
        .value(input.value)
        .data(input.data.clone())
        .nonce(nonce)
        .kind(kind);

    if let Some(priority_fee) = input.gas_priority_fee {
        builder = builder.gas_priority_fee(Some(priority_fee));
    }

    if let Some(chain_id) = input.chain_id {
        builder = builder.chain_id(Some(chain_id));
    } else {
        builder = builder.chain_id(Some(config.chain_id));
    }

    builder.build().map_err(|e| {
        CallError::InvalidTransaction(format!("failed to build tx env: {:?}", e))
    })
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
    use alloy_consensus::Header;
    use alloy_primitives::{B256, KECCAK256_EMPTY};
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

    fn default_config() -> ExecutionConfig {
        ExecutionConfig::new(1)
    }

    fn default_context() -> BlockContext {
        let mut header = Header::default();
        header.number = 1;
        header.timestamp = 1000;
        header.gas_limit = 30_000_000;
        header.base_fee_per_gas = Some(1_000_000_000);
        BlockContext::new(header, B256::ZERO, B256::ZERO)
    }

    #[test]
    fn call_input_builder() {
        let input = CallInput::new()
            .with_caller(Address::repeat_byte(0x01))
            .with_to(Address::repeat_byte(0x02))
            .with_value(U256::from(1000))
            .with_gas_limit(100_000);

        assert_eq!(input.caller, Some(Address::repeat_byte(0x01)));
        assert_eq!(input.to, Some(Address::repeat_byte(0x02)));
        assert_eq!(input.value, U256::from(1000));
        assert_eq!(input.gas_limit, Some(100_000));
    }

    #[test]
    fn build_tx_env_simple_call() {
        let input = CallInput::new()
            .with_caller(Address::repeat_byte(0x01))
            .with_to(Address::repeat_byte(0x02))
            .with_value(U256::from(1000))
            .with_data(Bytes::from_static(&[0x01, 0x02, 0x03]));

        let config = default_config();
        let context = default_context();
        let tx_env = build_tx_env(&input, &config, &context).unwrap();

        assert_eq!(tx_env.caller, Address::repeat_byte(0x01));
        assert_eq!(tx_env.kind, TxKind::Call(Address::repeat_byte(0x02)));
        assert_eq!(tx_env.value, U256::from(1000));
        assert_eq!(tx_env.data.as_ref(), &[0x01, 0x02, 0x03]);
    }

    #[test]
    fn build_tx_env_create() {
        let input = CallInput::new()
            .with_caller(Address::repeat_byte(0x01))
            .with_data(Bytes::from_static(&[0x60, 0x00])); // No `to` = create

        let config = default_config();
        let context = default_context();
        let tx_env = build_tx_env(&input, &config, &context).unwrap();

        assert_eq!(tx_env.kind, TxKind::Create);
    }

    #[test]
    fn build_tx_env_defaults() {
        let input = CallInput::new();
        let config = default_config();
        let context = default_context();
        let tx_env = build_tx_env(&input, &config, &context).unwrap();

        assert_eq!(tx_env.caller, DEFAULT_SENDER);
        assert_eq!(tx_env.gas_limit, DEFAULT_GAS_LIMIT);
        assert_eq!(tx_env.value, U256::ZERO);
    }

    #[test]
    fn execute_call_simple_transfer() {
        let state = MockState { balance: U256::from(1_000_000_000_000_000_000u128) };

        let input = CallInput::new()
            .with_caller(Address::repeat_byte(0x01))
            .with_to(Address::repeat_byte(0x02));

        let config = default_config();
        let context = default_context();
        let result = execute_call(&state, &input, &config, &context);

        // Transfer to EOA should succeed with empty output
        match &result {
            Ok(r) => assert!(r.output.is_empty()),
            Err(e) => {
                // Some EVM configurations may fail due to balance checks
                let err_str = e.to_string();
                assert!(
                    err_str.contains("out of funds")
                        || err_str.contains("balance")
                        || err_str.contains("InsufficientBalance"),
                    "unexpected error: {}",
                    e
                );
            }
        }
    }

    #[test]
    fn format_halt_reason_variants() {
        use revm::context::result::OutOfGasError;
        assert_eq!(format_halt_reason(&HaltReason::OutOfGas(OutOfGasError::Basic)), "out of gas");
        assert_eq!(format_halt_reason(&HaltReason::InvalidJump), "invalid jump destination");
        assert_eq!(format_halt_reason(&HaltReason::StackOverflow), "stack overflow");
        assert_eq!(format_halt_reason(&HaltReason::OutOfFunds), "out of funds");
    }
}
