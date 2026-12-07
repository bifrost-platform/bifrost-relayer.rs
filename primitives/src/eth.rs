use alloy::{
	network::Network,
	primitives::{
		Address, ChainId, U256,
		map::{AddressHashMap, AddressHashSet},
	},
	providers::{
		Provider, WalletProvider,
		fillers::{FillProvider, TxFiller},
	},
	signers::Signer,
};
use std::{collections::HashMap, str::FromStr, sync::Arc};
use tokio::sync::RwLock;
use url::Url;

use crate::{
	cli::EVMProvider,
	constants::{
		cli::DEFAULT_GET_LOGS_BATCH_SIZE,
		config::DEFAULT_HOOK_GAS_MULTIPLIER,
		errors::{INVALID_CONTRACT_ADDRESS, MISSING_CONTRACT_ADDRESS},
	},
	contracts::{
		authority::{AuthorityContract, AuthorityInstance},
		bitcoin_socket::{BitcoinSocketContract, BitcoinSocketInstance},
		blaze::{BlazeContract, BlazeInstance},
		btc_deposit_registry::{BtcDepositRegistryContract, BtcDepositRegistryInstance},
		chainlink_aggregator::{ChainlinkContract, ChainlinkInstance},
		erc20::Erc20Instance,
		hooks::{HooksContract, HooksInstance},
		registration_pool::{RegistrationPoolContract, RegistrationPoolInstance},
		relay_executive::{RelayExecutiveContract, RelayExecutiveInstance},
		relayer_manager::{RelayerManagerContract, RelayerManagerInstance},
		socket::{SocketContract, SocketInstance},
		socket_queue::{SocketQueueContract, SocketQueueInstance},
		vault::{VaultContract, VaultInstance},
	},
};

#[derive(Clone, Default)]
pub struct Signers(AddressHashMap<Arc<dyn Signer + Send + Sync>>);

impl Signers {
	pub fn get_signer(&self, address: &Address) -> Option<Arc<dyn Signer + Send + Sync>> {
		self.0.get(address).cloned()
	}

	pub fn register_signer(&mut self, signer: Arc<dyn Signer + Send + Sync>) {
		self.0.insert(signer.address(), signer);
	}

	pub fn signers_address(&self) -> Vec<Address> {
		self.0.keys().cloned().collect()
	}
}

/// Cache for contract instances and immutable metadata to avoid repeated instantiation and RPC calls.
pub struct ContractCache<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Cached ERC20 contract instances by address
	pub erc20s: RwLock<HashMap<Address, Arc<Erc20Instance<F, P, N>>>>,
	/// Cached ERC20 token decimals
	pub erc20_decimals: RwLock<HashMap<Address, u8>>,
}

impl<F, P, N: Network> Default for ContractCache<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn default() -> Self {
		Self { erc20s: RwLock::new(HashMap::new()), erc20_decimals: RwLock::new(HashMap::new()) }
	}
}

impl<F, P, N: Network> ContractCache<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	pub fn new() -> Self {
		Self::default()
	}
}

#[derive(Clone)]
/// The metadata of the EVM provider.
pub struct ProviderMetadata {
	/// The name of this provider.
	pub name: String,
	/// The provider URL. (Allowed values: `http`, `https`)
	pub url: Url,
	/// Id of chain which this client interact with.
	pub id: ChainId,
	/// The bitcoin chain ID used for CCCP.
	pub bitcoin_chain_id: Option<ChainId>,
	/// The total number of confirmations required for a block to be processed. (block
	/// confirmations + eth_getLogs batch size)
	pub block_confirmations: u64,
	/// The batch size used on `eth_getLogs()` requests.
	pub get_logs_batch_size: u64,
	/// The `get_block` request interval in milliseconds.
	pub call_interval: u64,
	/// The flag whether EIP-1559 is enabled.
	pub eip1559: bool,
	/// Relay direction when CCCP event points this chain as destination.
	pub if_destination_chain: RelayDirection,
	/// The flag whether the chain is Bifrost(native) or an external chain.
	pub is_native: bool,
	/// The flag whether the chain is relay target.
	pub is_relay_target: bool,
	/// Maximum fee in native currency wei the relayer will pay for a single `Hooks.execute()`.
	/// Hook execution is skipped if the estimated gas cost exceeds this value.
	pub max_hook_fee: Option<U256>,
	/// Maximum fee per gas in native currency wei of any relayer transaction.
	pub max_fee_per_gas: Option<u128>,
	/// Hook target contract addresses (`Variants.receiver`) whitelisted for feeless hook
	/// execution. `Hooks.execute()` is called with a zero fee when the receiver is a member.
	pub feeless_hook_contracts: AddressHashSet,
	/// The coefficient multiplied to the estimated gas of a `Hooks.execute()`/`Hooks.rollback()`
	/// transaction before it's set as the transaction's gas limit.
	pub hook_gas_multiplier: f64,
}

impl ProviderMetadata {
	pub fn new(
		evm_provider: EVMProvider,
		url: Url,
		bitcoin_chain_id: Option<ChainId>,
		is_native: bool,
	) -> Self {
		let get_logs_batch_size =
			evm_provider.get_logs_batch_size.unwrap_or(DEFAULT_GET_LOGS_BATCH_SIZE);
		Self {
			name: evm_provider.name,
			url,
			id: evm_provider.id,
			bitcoin_chain_id,
			block_confirmations: evm_provider
				.block_confirmations
				.saturating_add(get_logs_batch_size),
			get_logs_batch_size,
			call_interval: evm_provider.call_interval,
			eip1559: evm_provider.eip1559.unwrap_or(false),
			is_native,
			if_destination_chain: match is_native {
				true => RelayDirection::Inbound,
				false => RelayDirection::Outbound,
			},
			is_relay_target: evm_provider.is_relay_target,
			max_hook_fee: evm_provider.max_hook_fee.map(U256::from),
			max_fee_per_gas: evm_provider.max_fee_per_gas,
			feeless_hook_contracts: evm_provider
				.feeless_hook_contracts
				.unwrap_or_default()
				.iter()
				.map(|address| Address::from_str(address).expect(INVALID_CONTRACT_ADDRESS))
				.collect(),
			hook_gas_multiplier: evm_provider
				.hook_gas_multiplier
				.unwrap_or(DEFAULT_HOOK_GAS_MULTIPLIER),
		}
	}
}

#[derive(Clone)]
pub struct AggregatorContracts<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Chainlink usdc/usd aggregator
	pub chainlink_usdc_usd: Option<ChainlinkInstance<F, P, N>>,
	/// Chainlink usdt/usd aggregator
	pub chainlink_usdt_usd: Option<ChainlinkInstance<F, P, N>>,
	/// Chainlink dai/usd aggregator
	pub chainlink_dai_usd: Option<ChainlinkInstance<F, P, N>>,
	/// Chainlink btc/usd aggregator
	pub chainlink_btc_usd: Option<ChainlinkInstance<F, P, N>>,
	/// Chainlink wbtc/usd aggregator
	pub chainlink_wbtc_usd: Option<ChainlinkInstance<F, P, N>>,
	/// Chainlink cbbtc/usd aggregator
	pub chainlink_cbbtc_usd: Option<ChainlinkInstance<F, P, N>>,
	/// Chainlink jpy/usd aggregator
	pub chainlink_jpy_usd: Option<ChainlinkInstance<F, P, N>>,
}

impl<F, P, N: Network> AggregatorContracts<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	pub fn new(
		provider: Arc<FillProvider<F, P, N>>,
		chainlink_usdc_usd_address: Option<String>,
		chainlink_usdt_usd_address: Option<String>,
		chainlink_dai_usd_address: Option<String>,
		chainlink_btc_usd_address: Option<String>,
		chainlink_wbtc_usd_address: Option<String>,
		chainlink_cbbtc_usd_address: Option<String>,
		chainlink_jpy_usd_address: Option<String>,
	) -> Self {
		let create_contract_instance = |address: String| {
			ChainlinkContract::new(
				Address::from_str(&address).expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			)
		};

		Self {
			chainlink_usdc_usd: chainlink_usdc_usd_address.map(create_contract_instance),
			chainlink_usdt_usd: chainlink_usdt_usd_address.map(create_contract_instance),
			chainlink_dai_usd: chainlink_dai_usd_address.map(create_contract_instance),
			chainlink_btc_usd: chainlink_btc_usd_address.map(create_contract_instance),
			chainlink_wbtc_usd: chainlink_wbtc_usd_address.map(create_contract_instance),
			chainlink_cbbtc_usd: chainlink_cbbtc_usd_address.map(create_contract_instance),
			chainlink_jpy_usd: chainlink_jpy_usd_address.map(create_contract_instance),
		}
	}

	/// Returns true if any chainlink price feed is configured.
	pub fn has_any_feeds(&self) -> bool {
		self.chainlink_usdc_usd.is_some()
			|| self.chainlink_usdt_usd.is_some()
			|| self.chainlink_dai_usd.is_some()
			|| self.chainlink_btc_usd.is_some()
			|| self.chainlink_wbtc_usd.is_some()
			|| self.chainlink_cbbtc_usd.is_some()
	}
}

impl<F, P, N: Network> Default for AggregatorContracts<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn default() -> Self {
		Self {
			chainlink_usdc_usd: None,
			chainlink_usdt_usd: None,
			chainlink_dai_usd: None,
			chainlink_btc_usd: None,
			chainlink_wbtc_usd: None,
			chainlink_cbbtc_usd: None,
			chainlink_jpy_usd: None,
		}
	}
}

#[derive(Clone)]
/// The protocol contract instances of the EVM provider.
pub struct ProtocolContracts<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// SocketContract
	pub socket: SocketInstance<F, P, N>,
	/// AuthorityContract
	pub authority: AuthorityInstance<F, P, N>,
	/// VaultContract
	pub vault: VaultInstance<F, P, N>,
	/// Legacy SocketContract (L-Socket, external chains only during N-contract migration)
	pub legacy_socket: Option<SocketInstance<F, P, N>>,
	/// Legacy VaultContract (L-Vault, external chains only during N-contract migration)
	pub legacy_vault: Option<VaultInstance<F, P, N>>,
	/// HooksContract
	pub hooks: Option<HooksInstance<F, P, N>>,
	/// RelayerManagerContract (Bifrost only)
	pub relayer_manager: Option<RelayerManagerInstance<F, P, N>>,
	/// BitcoinSocketContract (Bifrost only)
	pub bitcoin_socket: Option<BitcoinSocketInstance<F, P, N>>,
	/// SocketQueueContract (Bifrost only)
	pub socket_queue: Option<SocketQueueInstance<F, P, N>>,
	/// RegistrationPoolContract (Bifrost only)
	pub registration_pool: Option<RegistrationPoolInstance<F, P, N>>,
	/// RelayExecutiveContract (Bifrost only)
	pub relay_executive: Option<RelayExecutiveInstance<F, P, N>>,
	/// BlazeContract (Bifrost only)
	pub blaze: Option<BlazeInstance<F, P, N>>,
	/// Koyomi BtcDepositRegistry (Bifrost only, optional)
	pub btc_deposit_registry: Option<BtcDepositRegistryInstance<F, P, N>>,
}

impl<F, P, N: Network> ProtocolContracts<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Instantiates the protocol contracts. The Bitcoin contracts are only bound on Bifrost
	/// when `btc_enabled` is set.
	pub fn new(
		is_native: bool,
		btc_enabled: bool,
		provider: Arc<FillProvider<F, P, N>>,
		evm_provider: EVMProvider,
	) -> Self {
		let mut contracts = Self {
			socket: SocketContract::new(
				Address::from_str(&evm_provider.socket_address).expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			),
			authority: AuthorityContract::new(
				Address::from_str(&evm_provider.authority_address).expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			),
			vault: VaultContract::new(
				Address::from_str(&evm_provider.vault_address).expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			),
			legacy_socket: None,
			legacy_vault: None,
			hooks: evm_provider.hooks_address.map(|address| {
				HooksContract::new(
					Address::from_str(&address).expect(INVALID_CONTRACT_ADDRESS),
					provider.clone(),
				)
			}),
			relayer_manager: None,
			bitcoin_socket: None,
			socket_queue: None,
			registration_pool: None,
			relay_executive: None,
			blaze: None,
			btc_deposit_registry: None,
		};
		if is_native {
			contracts.relayer_manager = Some(RelayerManagerContract::new(
				Address::from_str(
					&evm_provider.relayer_manager_address.expect(MISSING_CONTRACT_ADDRESS),
				)
				.expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			));
		}
		if is_native && btc_enabled {
			contracts.bitcoin_socket = Some(BitcoinSocketContract::new(
				Address::from_str(
					&evm_provider.bitcoin_socket_address.expect(MISSING_CONTRACT_ADDRESS),
				)
				.expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			));
			contracts.socket_queue = Some(SocketQueueContract::new(
				Address::from_str(
					&evm_provider.socket_queue_address.expect(MISSING_CONTRACT_ADDRESS),
				)
				.expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			));
			contracts.registration_pool = Some(RegistrationPoolContract::new(
				Address::from_str(
					&evm_provider.registration_pool_address.expect(MISSING_CONTRACT_ADDRESS),
				)
				.expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			));
			contracts.relay_executive = Some(RelayExecutiveContract::new(
				Address::from_str(
					&evm_provider.relay_executive_address.expect(MISSING_CONTRACT_ADDRESS),
				)
				.expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			));
			contracts.blaze = Some(BlazeContract::new(
				Address::from_str(&evm_provider.blaze_address.expect(MISSING_CONTRACT_ADDRESS))
					.expect(INVALID_CONTRACT_ADDRESS),
				provider.clone(),
			));
			contracts.btc_deposit_registry =
				evm_provider.btc_deposit_registry_address.map(|address| {
					BtcDepositRegistryContract::new(
						Address::from_str(&address).expect(INVALID_CONTRACT_ADDRESS),
						provider.clone(),
					)
				});
		} else {
			contracts.legacy_socket = evm_provider.legacy_socket_address.map(|address| {
				SocketContract::new(
					Address::from_str(&address).expect(INVALID_CONTRACT_ADDRESS),
					provider.clone(),
				)
			});
			contracts.legacy_vault = evm_provider.legacy_vault_address.map(|address| {
				VaultContract::new(
					Address::from_str(&address).expect(INVALID_CONTRACT_ADDRESS),
					provider.clone(),
				)
			});
		}
		contracts
	}
}

#[derive(Clone, Debug)]
/// Coefficients to multiply the estimated gas amount.
pub enum GasCoefficient {
	/// The lowest coefficient. Only used on transaction submissions to external chains.
	Low,
	/// The medium coefficient. Only used on transaction submissions to Bifrost.
	Mid,
	/// The high coefficient. Currently not in used.
	High,
}

impl From<bool> for GasCoefficient {
	fn from(is_native: bool) -> Self {
		if is_native { GasCoefficient::Mid } else { GasCoefficient::Low }
	}
}

impl From<GasCoefficient> for f64 {
	fn from(value: GasCoefficient) -> Self {
		match value {
			GasCoefficient::Low => 1.2,
			GasCoefficient::Mid => 5.0,
			GasCoefficient::High => 10.0,
		}
	}
}

#[derive(Clone, Copy, Debug)]
/// The roundup event status.
pub enum RoundUpEventStatus {
	/// A single relayer has relayed a `RoundUp` event, however the quorum wasn't reached yet.
	NextAuthorityRelayed = 9,
	/// A single relayer has relayed a `RoundUp` event and the quorum has been reached.
	NextAuthorityCommitted,
}

/// A status value the contracts never emit. It can only come from a faulty or dishonest RPC
/// answer, so callers skip the log or return an error instead of panicking.
#[derive(Debug, thiserror::Error)]
#[error("unknown {kind} status: {value}")]
pub struct UnknownStatus {
	pub kind: &'static str,
	pub value: u8,
}

impl TryFrom<u8> for RoundUpEventStatus {
	type Error = UnknownStatus;

	fn try_from(status: u8) -> Result<Self, Self::Error> {
		match status {
			9 => Ok(RoundUpEventStatus::NextAuthorityRelayed),
			10 => Ok(RoundUpEventStatus::NextAuthorityCommitted),
			value => Err(UnknownStatus { kind: "roundup event", value }),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
/// The socket event status.
pub enum SocketEventStatus {
	/// When the `SocketMessage` with given request ID does not exist
	/// on a certain chain, the status will be `None`.
	None,
	/// A bridge request has been successfully initialized on the source chain.
	Requested,
	/// The opposite side of `Requested`.
	Failed,
	/// A bridge request has been successfully executed on the destination chain.
	Executed,
	/// The opposite side of `Executed`.
	Reverted,
	/// A bridge request has been accepted on Bifrost.
	Accepted,
	/// The opposite side of `Accepted`.
	Rejected,
	/// A bridge request has been successfully committed back to the source chain.
	Committed,
	/// The opposite side of `Committed`.
	/// The bridged asset will be refunded to the user.
	Rollbacked,
}

impl TryFrom<u8> for SocketEventStatus {
	type Error = UnknownStatus;

	fn try_from(status: u8) -> Result<Self, Self::Error> {
		Ok(match status {
			0 => SocketEventStatus::None,
			1 => SocketEventStatus::Requested,
			2 => SocketEventStatus::Failed,
			3 => SocketEventStatus::Executed,
			4 => SocketEventStatus::Reverted,
			5 => SocketEventStatus::Accepted,
			6 => SocketEventStatus::Rejected,
			7 => SocketEventStatus::Committed,
			8 => SocketEventStatus::Rollbacked,
			value => return Err(UnknownStatus { kind: "socket event", value }),
		})
	}
}

impl TryFrom<&u8> for SocketEventStatus {
	type Error = UnknownStatus;

	fn try_from(value: &u8) -> Result<Self, Self::Error> {
		Self::try_from(*value)
	}
}

impl From<SocketEventStatus> for u8 {
	fn from(status: SocketEventStatus) -> Self {
		match status {
			SocketEventStatus::None => 0,
			SocketEventStatus::Requested => 1,
			SocketEventStatus::Failed => 2,
			SocketEventStatus::Executed => 3,
			SocketEventStatus::Reverted => 4,
			SocketEventStatus::Accepted => 5,
			SocketEventStatus::Rejected => 6,
			SocketEventStatus::Committed => 7,
			SocketEventStatus::Rollbacked => 8,
		}
	}
}

#[derive(Clone, Copy, Debug)]
/// The CCCP protocols relay direction.
pub enum RelayDirection {
	/// From external network, to bifrost network.
	Inbound,
	/// From bifrost network, to external network.
	Outbound,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
/// The state for bootstrapping
pub enum BootstrapState {
	/// phase 0-1. check if the node is in syncing
	NodeSyncing,
	/// phase 0-2. check if stalled transactions are flushed
	FlushingStalledTransactions,
	/// phase 1-1. emit all pushed RoundUp event
	BootstrapRoundUpPhase1,
	/// phase 1-2. bootstrap for RoundUp event
	BootstrapRoundUpPhase2,
	/// phase 2-1. bootstrap for Socket queue (on_flight_poll / finalize_poll)
	BootstrapSocketRelayQueue,
	/// phase 2-2. bootstrap for Socket relay event
	BootstrapSocketRelay,
	/// phase 3. process for latest block as normal
	NormalStart,
}

#[derive(Clone, Debug)]
/// The built relay transaction request.
pub struct BuiltRelayTransaction<N: Network> {
	/// The raw transaction request body.
	pub tx_request: N::TransactionRequest,
	/// The flag whether if the destination is an external chain.
	pub is_external: bool,
}

impl<N: Network> BuiltRelayTransaction<N> {
	pub fn new(tx_request: N::TransactionRequest, is_external: bool) -> Self {
		Self { tx_request, is_external }
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn unknown_statuses_are_errors_not_panics() {
		assert_eq!(SocketEventStatus::try_from(8u8).unwrap(), SocketEventStatus::Rollbacked);
		assert!(SocketEventStatus::try_from(9u8).is_err());
		assert!(SocketEventStatus::try_from(&u8::MAX).is_err());
		assert!(matches!(
			RoundUpEventStatus::try_from(10u8),
			Ok(RoundUpEventStatus::NextAuthorityCommitted)
		));
		assert!(RoundUpEventStatus::try_from(8u8).is_err());
	}
}
