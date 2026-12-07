use std::{
	collections::{BTreeMap, HashSet},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};
use tokio::sync::{RwLock, watch};

use alloy::{
	network::Network,
	primitives::{B256, ChainId, keccak256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
	rpc::types::{Filter, Log},
	sol_types::{SolEvent, SolType},
};
use eyre::Result;
use subxt::{OnlineClient, rpcs::LegacyRpcMethods, utils::H256};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use br_primitives::{
	bootstrap::BootstrapSharedData,
	contracts::socket::{
		Socket_Struct::{Instruction, RequestID, Socket_Message, Task_Params},
		SocketContract::Socket,
	},
	eth::BootstrapState,
	substrate::{CustomConfig, bifrost_runtime, create_rpc_client},
	utils::sub_display_format,
};

use crate::eth::{ClientMap, EthClient, traits::BootstrapHandler};
use crate::sol::client::SolClient;

const SUB_LOG_TARGET: &str = "socket-onflight-handler";

/// Consecutive confirmation checks that find the source transaction without the approved Socket
/// log (none visible, a different one, or a reverted receipt) before a Standard transfer is
/// given up. One check per Bifrost block, so this is about five minutes: Bifrost RPC nodes have
/// lagged about two minutes behind the heavy payout blocks after a roundup, and a load balancer
/// can serve the receipt and the logs from nodes at different heights.
const MAX_UNBACKED_CHECKS: u32 = 100;

/// Message sent from SocketOnflightHandler to SocketRelayHandler.
#[derive(Clone, Debug)]
pub struct SocketOnflightMessage {
	/// The decoded socket message.
	pub socket_message: Socket_Message,
	/// The asset index hash.
	pub asset_index_hash: H256,
	/// The sequence ID.
	pub sequence_id: u128,
}

/// Sender type for SocketOnflight messages.
pub type SocketOnflightSender = UnboundedSender<SocketOnflightMessage>;
/// Receiver type for SocketOnflight messages.
pub type SocketOnflightReceiver = UnboundedReceiver<SocketOnflightMessage>;

/// Represents a Standard transfer pending block confirmations.
#[derive(Clone, Debug)]
struct PendingStandardTransfer {
	/// The decoded socket message.
	socket_message: Socket_Message,
	/// The asset index hash.
	asset_index_hash: H256,
	/// The sequence ID.
	sequence_id: u128,
	/// The source chain ID (for block confirmation checks).
	src_chain_id: ChainId,
	/// The destination chain ID (for routing to correct SocketRelayHandler).
	dst_chain_id: ChainId,
	/// The source transaction hash (for reorg verification).
	src_tx_id: B256,
	/// The source block number where the transaction was included (for reorg verification).
	src_block_number: u64,
	/// The msg_hash (keccak256 of socket message) for processed_transfers tracking.
	msg_hash: H256,
	/// Consecutive checks that found the source transaction without the approved log.
	unbacked_checks: u32,
}

/// Result of source transaction verification.
enum TxVerificationResult {
	/// Transaction succeeded and still emits the approved Socket message, with its block number.
	Valid { block_number: Option<u64> },
	/// Transaction receipt not found (reorged out completely).
	NotFound,
	/// Transaction is mined but reverted, or no longer emits the approved message (a re-mine
	/// behind another request changes its sequence). The approval is not backed by the source
	/// chain, so the transfer must never be relayed.
	Mismatch,
	/// Transaction succeeded but none of its Socket logs is visible yet, e.g. the provider has
	/// not indexed the block on every backend. Checked again on the next tick.
	LogsNotVisible,
}

/// The handler that processes `TransferPolled` events from Bifrost Substrate chain.
///
/// This is a single-instance handler that:
/// 1. Receives a block tick from the Bifrost `EventManager` for every scanned block, and reads
///    the `OnFlightTransfers` storage snapshot at that block. It deliberately does not hold a
///    Substrate subscription: a dropped WebSocket (e.g. a node restart) would end the stream and
///    the storage read only needs the latest state anyway.
/// 2. Processes TransferPolled events from cccp-relay-queue pallet
/// 3. For Fast transfers: immediately sends to destination chain's SocketRelayHandler
/// 4. For Standard transfers: waits for block_confirmations, then sends to SocketRelayHandler
pub struct SocketOnflightHandler<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	/// The bifrost client (used for block_confirmations config).
	bifrost_client: Arc<EthClient<F, P, N>>,
	/// The entire clients instantiated in the system. <chain_id, Arc<EthClient>>
	system_clients: Arc<ClientMap<F, P, N>>,
	/// Solana clients keyed by CCCP `ChainId`. Used to detect whether an
	/// `OnFlightTransfers` entry's `src_chain_id` is a Solana cluster so the
	/// Standard branch can skip the EVM-style block-confirmation wait
	/// (Solana txs are read at `finalized` commitment by sol-inbound, so by
	/// the time the BFC OnFlight entry exists the source tx is already past
	/// reorg risk).
	sol_clients: Arc<BTreeMap<ChainId, SolClient>>,
	/// The Substrate client for event subscription.
	sub_client: OnlineClient<CustomConfig>,
	/// The legacy RPC methods for querying best block.
	sub_rpc: LegacyRpcMethods<subxt::config::RpcConfigFor<CustomConfig>>,
	/// The block tick from the Bifrost `EventManager`: the newest block number it has scanned.
	/// Bursts of ticks are coalesced by the `watch` channel, so each wake-up scans the latest
	/// state exactly once.
	block_receiver: watch::Receiver<u64>,
	/// The senders for each chain's SocketRelayHandler. <chain_id, Sender>
	onflight_senders: Arc<BTreeMap<ChainId, SocketOnflightSender>>,
	/// The bootstrap shared data.
	bootstrap_shared_data: Arc<BootstrapSharedData>,
	/// Pending Standard transfers waiting for block confirmations.
	pending_standard_transfers: Arc<RwLock<Vec<PendingStandardTransfer>>>,
	/// Already processed transfers to avoid duplicate processing. Key: msg_hash (keccak256 of socket message)
	processed_transfers: Arc<RwLock<HashSet<H256>>>,
	/// Whether the initial bootstrap phase wait has already been satisfied. The bootstrap state
	/// machine passes `BootstrapSocketRelay` exactly once per process, so a restarted `run` must
	/// not wait for it again or it would block forever.
	initial_bootstrap_done: AtomicBool,
}

impl<F, P, N: Network> SocketOnflightHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	/// Instantiates a new `SocketOnflightHandler` instance.
	pub async fn new(
		bifrost_client: Arc<EthClient<F, P, N>>,
		system_clients: Arc<ClientMap<F, P, N>>,
		sol_clients: Arc<BTreeMap<ChainId, SolClient>>,
		sub_client: OnlineClient<CustomConfig>,
		sub_rpc_url: String,
		block_receiver: watch::Receiver<u64>,
		onflight_senders: Arc<BTreeMap<ChainId, SocketOnflightSender>>,
		bootstrap_shared_data: Arc<BootstrapSharedData>,
	) -> Result<Self> {
		let rpc_client = create_rpc_client(&sub_rpc_url).await?;
		let sub_rpc =
			LegacyRpcMethods::<subxt::config::RpcConfigFor<CustomConfig>>::new(rpc_client);

		Ok(Self {
			bifrost_client,
			system_clients,
			sol_clients,
			sub_client,
			sub_rpc,
			block_receiver,
			onflight_senders,
			bootstrap_shared_data,
			pending_standard_transfers: Arc::new(RwLock::new(Vec::new())),
			processed_transfers: Arc::new(RwLock::new(HashSet::new())),
			initial_bootstrap_done: AtomicBool::new(false),
		})
	}

	/// Run the handler main loop.
	pub async fn run(&mut self) -> Result<()> {
		// Always run bootstrap - recovery should happen regardless of bootstrap setting
		// This avoids race condition with SocketRelayHandler which shares the same chain_id
		self.bootstrap().await?;

		// Note: No explicit wait_for_all_chains_bootstrapped() here, but the block tick below is
		// produced by the Bifrost EventManager, which only starts scanning once every chain has
		// reached NormalStart. That is the same gate SocketRelayHandler sits behind before it
		// reads the onflight channel, so nothing is lost: OnFlight entries approved during other
		// handlers' bootstrap stay in storage and are picked up by the first scan.

		log::info!(
			target: &self.bifrost_client.get_chain_name(),
			"-[{}] 🚀 Started listening for OnFlight transfers",
			sub_display_format(SUB_LOG_TARGET),
		);

		// Drive the storage scan off the Bifrost EventManager's block tick. RPC failures during a
		// scan (including a Substrate node restart) are logged and retried on the next tick; they
		// never end the loop. `changed()` only fails if the EventManager (the sender) is dropped,
		// which cannot happen while its essential task is alive, so that arm is a last resort.
		loop {
			if self.block_receiver.changed().await.is_err() {
				return Err(eyre::eyre!("Bifrost EventManager block channel closed"));
			}
			let tick_block = *self.block_receiver.borrow_and_update();

			if let Err(e) = self.scan_on_flight_transfers().await {
				br_primitives::log_and_capture!(
					error,
					&self.bifrost_client.get_chain_name(),
					SUB_LOG_TARGET,
					self.bifrost_client.address().await,
					"❗️ Error scanning OnFlight transfers (triggered by Bifrost block #{}): {:?}",
					tick_block,
					e
				);
			}
		}
	}

	/// Scans the `OnFlightTransfers` storage at the current best block and forwards newly
	/// approved transfers. The block tick is only a trigger; the scan always reads the latest
	/// state, so coalesced or skipped ticks are harmless.
	async fn scan_on_flight_transfers(&self) -> Result<()> {
		use bifrost_runtime::runtime_types::pallet_cccp_relay_queue::TransferOption;

		// First, process any pending Standard transfers that have been confirmed
		self.process_pending_standard_transfers().await;

		// Query OnFlightTransfers storage directly instead of relying on events
		let block_hash = self
			.sub_rpc
			.chain_get_block_hash(None)
			.await?
			.ok_or_else(|| eyre::eyre!("Bifrost node returned no best block hash"))?;
		let at = self
			.sub_client
			.at_block(subxt::backend::BlockRef::from_hash(block_hash))
			.await?;
		let storage = at.storage();

		let storage_query = bifrost_runtime::storage().cccp_relay_queue().on_flight_transfers();
		let mut iter = storage.iter(storage_query, ()).await?;

		// Collect current OnFlight transfer keys from storage for cleanup
		let mut current_storage_keys: HashSet<H256> = HashSet::new();

		while let Some(item) = iter.next().await {
			let kv = item?;
			let transfer_info = kv.value().decode()?;

			// Compute msg_hash from the socket message (msg_hash = keccak256(socket_message))
			let msg_hash = H256(keccak256(&transfer_info.socket_message).0);

			// All transfers in OnFlightTransfers are approved (no TransferStatus check needed)

			// Track this key as currently in storage
			current_storage_keys.insert(msg_hash);

			// Check if already processed
			{
				let processed = self.processed_transfers.read().await;
				if processed.contains(&msg_hash) {
					continue;
				}
			}

			// Decode the socket message
			let socket_message = match decode_socket_message(&transfer_info.socket_message) {
				Ok(msg) => msg,
				Err(e) => {
					br_primitives::log_and_capture!(
						error,
						&self.bifrost_client.get_chain_name(),
						SUB_LOG_TARGET,
						self.bifrost_client.address().await,
						"❗️ Failed to decode socket message: {:?}",
						e
					);
					continue;
				},
			};

			let sequence_id = socket_message.req_id.sequence;
			let asset_index_hash = H256(socket_message.params.tokenIDX0.0);
			let dst_chain_id = Into::<u32>::into(socket_message.ins_code.ChainIndex) as ChainId;
			let src_chain_id = transfer_info.src_chain_id as ChainId;
			let src_tx_id = B256::from_slice(&transfer_info.src_tx_id.0);

			// Check TransferOption: Fast or Standard
			let is_fast = matches!(transfer_info.option, TransferOption::Fast);

			if is_fast {
				// Fast transfer: send immediately to destination chain handler
				log::info!(
					target: &self.bifrost_client.get_chain_name(),
					"-[{}] ⚡ OnFlight (Fast) approved: msg_hash={}, asset={}, seq={}, dst_chain={}",
					sub_display_format(SUB_LOG_TARGET),
					msg_hash,
					asset_index_hash,
					sequence_id,
					dst_chain_id,
				);

				self.send_to_socket_relay_handler(
					src_chain_id,
					dst_chain_id,
					socket_message,
					asset_index_hash,
					sequence_id,
				)
				.await;

				// Mark as processed
				self.processed_transfers.write().await.insert(msg_hash);
			} else if self.sol_clients.contains_key(&src_chain_id) {
				// Standard transfer from a Solana cluster — bypass the
				// EVM-style "wait N source-block confirmations" check
				// (Solana txs land at `finalized` commitment, so by the
				// time this `OnFlightTransfers` entry exists the source
				// tx is already past supermajority finality).
				//
				// Crucially, this Solana-source path *must* still forward
				// to `socket-relay-handler` to advance the BFC EVM Socket
				// contract state — empirically the substrate path alone
				// (`on_flight_poll` + `blaze::submit_outbound_requests`)
				// does NOT register the request in the EVM Socket, so
				// without this forward the `get_request` stays at status
				// 0 and `finalize_poll` later trips its
				// `MessageStatusMismatch` precondition (which requires
				// the EVM Socket to show Accepted/Rejected).
				//
				// We mark `processed_transfers` immediately after
				// dispatching so the next BFC block's
				// `process_substrate_block` tick doesn't re-emit a vote
				// — `socket-relay-handler`'s own retry queue handles its
				// own internal retries on send failure, distinct from
				// our entry-level dedupe here.
				log::info!(
					target: &self.bifrost_client.get_chain_name(),
					"-[{}] 📋 OnFlight (Standard, Solana src) approved: msg_hash={}, asset={}, seq={}, src_chain={}, dst_chain={}, src_tx={}",
					sub_display_format(SUB_LOG_TARGET),
					msg_hash,
					asset_index_hash,
					sequence_id,
					src_chain_id,
					dst_chain_id,
					src_tx_id,
				);

				self.send_to_socket_relay_handler(
					src_chain_id,
					dst_chain_id,
					socket_message,
					asset_index_hash,
					sequence_id,
				)
				.await;

				// Mark as processed
				self.processed_transfers.write().await.insert(msg_hash);
			} else {
				// Standard transfer: add to pending and wait for source chain block confirmations
				let block_confirmations = self.get_block_confirmations(src_chain_id);

				// Get the actual block number where the source transaction was included
				let src_block_number = match self.get_tx_block_number(src_chain_id, src_tx_id).await
				{
					Ok(Some(block)) => block,
					Ok(None) => {
						log::warn!(
							target: &self.bifrost_client.get_chain_name(),
							"-[{}] Transaction {} not found on chain {}, skipping",
							sub_display_format(SUB_LOG_TARGET),
							src_tx_id,
							src_chain_id,
						);
						continue;
					},
					Err(e) => {
						log::warn!(
							target: &self.bifrost_client.get_chain_name(),
							"-[{}] Failed to get tx block number for {} on chain {}: {:?}",
							sub_display_format(SUB_LOG_TARGET),
							src_tx_id,
							src_chain_id,
							e,
						);
						continue;
					},
				};

				log::info!(
					target: &self.bifrost_client.get_chain_name(),
					"-[{}] 📋 OnFlight (Standard) approved: msg_hash={}, asset={}, seq={}, src_chain={}, dst_chain={}, src_tx={}, src_block={}, waiting for {} block confirmations",
					sub_display_format(SUB_LOG_TARGET),
					msg_hash,
					asset_index_hash,
					sequence_id,
					src_chain_id,
					dst_chain_id,
					src_tx_id,
					src_block_number,
					block_confirmations,
				);

				let pending_transfer = PendingStandardTransfer {
					socket_message,
					asset_index_hash,
					sequence_id,
					src_chain_id,
					dst_chain_id,
					src_tx_id,
					src_block_number,
					msg_hash,
					unbacked_checks: 0,
				};

				self.pending_standard_transfers.write().await.push(pending_transfer);

				// Mark as processed (added to pending)
				self.processed_transfers.write().await.insert(msg_hash);
			}
		}

		// Cleanup: remove keys from processed_transfers that are no longer in storage (completed/removed)
		{
			let mut processed = self.processed_transfers.write().await;
			let before_count = processed.len();
			processed.retain(|key| current_storage_keys.contains(key));
			let removed_count = before_count - processed.len();
			if removed_count > 0 {
				log::debug!(
					target: &self.bifrost_client.get_chain_name(),
					"-[{}] Cleaned up {} completed transfers from processed_transfers cache",
					sub_display_format(SUB_LOG_TARGET),
					removed_count,
				);
			}
		}

		Ok(())
	}

	/// Process pending Standard transfers that have received enough block confirmations on the source chain.
	async fn process_pending_standard_transfers(&self) {
		// Get all pending transfers
		let pending_transfers: Vec<PendingStandardTransfer> =
			{ self.pending_standard_transfers.read().await.clone() };

		if pending_transfers.is_empty() {
			return;
		}

		let mut transfers_to_remove: Vec<usize> = Vec::new();
		let mut transfers_to_process: Vec<PendingStandardTransfer> = Vec::new();

		// Track transfers that need block number update (reorg detected but tx still valid)
		let mut transfers_to_update: Vec<(usize, u64)> = Vec::new();

		// Track msg_hashes to remove from processed_transfers (reorged out transfers)
		let mut hashes_to_unmark: Vec<H256> = Vec::new();

		// Track transfers whose source transaction was found without the approved log
		let mut transfers_unbacked: Vec<usize> = Vec::new();

		// Check each pending transfer
		for (idx, transfer) in pending_transfers.iter().enumerate() {
			let block_confirmations = self.get_block_confirmations(transfer.src_chain_id);

			// Get current block number from source chain
			let current_src_block =
				match self.get_src_chain_block_number(transfer.src_chain_id).await {
					Ok(block) => block,
					Err(e) => {
						log::warn!(
							target: &self.bifrost_client.get_chain_name(),
							"-[{}] Failed to get source chain {} block number: {:?}",
							sub_display_format(SUB_LOG_TARGET),
							transfer.src_chain_id,
							e,
						);
						continue;
					},
				};

			// Check if enough blocks have passed on the source chain
			if current_src_block.saturating_sub(transfer.src_block_number) >= block_confirmations {
				// Verify the source transaction and get its block number in a single RPC call
				match self
					.verify_src_transaction(
						transfer.src_chain_id,
						transfer.src_tx_id,
						&transfer.socket_message,
					)
					.await
				{
					Ok(TxVerificationResult::Valid { block_number }) => {
						match block_number {
							Some(tx_block) if tx_block == transfer.src_block_number => {
								// Block number matches, no reorg, process the transfer
								transfers_to_process.push(transfer.clone());
								transfers_to_remove.push(idx);
							},
							Some(tx_block) => {
								// Block number changed due to reorg, update and wait again
								log::info!(
									target: &self.bifrost_client.get_chain_name(),
									"-[{}] 🔄 Reorg detected for tx {}: block {} -> {}, waiting for confirmations again",
									sub_display_format(SUB_LOG_TARGET),
									transfer.src_tx_id,
									transfer.src_block_number,
									tx_block,
								);
								transfers_to_update.push((idx, tx_block));
							},
							None => {
								// Receipt exists but block_number is None (shouldn't normally happen)
								// Be conservative and keep waiting
								log::warn!(
									target: &self.bifrost_client.get_chain_name(),
									"-[{}] Transaction {} has receipt but no block number, keeping in pending",
									sub_display_format(SUB_LOG_TARGET),
									transfer.src_tx_id,
								);
							},
						}
					},
					Ok(TxVerificationResult::NotFound) => {
						// Transaction was reorged out completely, remove from pending
						log::warn!(
							target: &self.bifrost_client.get_chain_name(),
							"-[{}] ⚠️ Standard transfer invalidated (reorged out): asset={}, seq={}, src_tx={}",
							sub_display_format(SUB_LOG_TARGET),
							transfer.asset_index_hash,
							transfer.sequence_id,
							transfer.src_tx_id,
						);
						transfers_to_remove.push(idx);
						// Also unmark from processed_transfers so it can be re-processed
						// if the Substrate chain still has the entry and it reappears
						hashes_to_unmark.push(transfer.msg_hash);
					},
					Ok(
						verdict @ (TxVerificationResult::Mismatch
						| TxVerificationResult::LogsNotVisible),
					) => {
						let reason = match verdict {
							TxVerificationResult::Mismatch => {
								"reverted or emits a different message"
							},
							_ => "shows no Socket log",
						};
						if transfer.unbacked_checks + 1 < MAX_UNBACKED_CHECKS {
							// may be a lagging log index or one inconsistent answer: check again
							log::info!(
								target: &self.bifrost_client.get_chain_name(),
								"-[{}] Source tx {} {}, checking again next block",
								sub_display_format(SUB_LOG_TARGET),
								transfer.src_tx_id,
								reason,
							);
							transfers_unbacked.push(idx);
						} else {
							// stays in processed_transfers: re-queueing it would only fail again
							br_primitives::log_and_capture!(
								warn,
								&self.bifrost_client.get_chain_name(),
								SUB_LOG_TARGET,
								"⚠️ Standard transfer not relayed, source tx {} after {} checks: asset={}, seq={}, src_tx={}",
								reason,
								MAX_UNBACKED_CHECKS,
								transfer.asset_index_hash,
								transfer.sequence_id,
								transfer.src_tx_id,
							);
							transfers_to_remove.push(idx);
						}
					},
					Err(e) => {
						log::warn!(
							target: &self.bifrost_client.get_chain_name(),
							"-[{}] Failed to verify source transaction: {:?}",
							sub_display_format(SUB_LOG_TARGET),
							e,
						);
						// Keep in pending list to retry later
					},
				}
			}
		}

		// Update block numbers for reorged transfers
		if !transfers_to_update.is_empty() {
			let mut pending = self.pending_standard_transfers.write().await;
			for (idx, new_block) in transfers_to_update {
				if idx < pending.len() {
					pending[idx].src_block_number = new_block;
					pending[idx].unbacked_checks = 0;
				}
			}
		}

		if !transfers_unbacked.is_empty() {
			let mut pending = self.pending_standard_transfers.write().await;
			for idx in transfers_unbacked {
				if let Some(transfer) = pending.get_mut(idx) {
					transfer.unbacked_checks += 1;
				}
			}
		}

		// Remove processed/invalidated transfers from pending list
		if !transfers_to_remove.is_empty() {
			let mut pending = self.pending_standard_transfers.write().await;
			// Remove in reverse order to maintain indices
			for idx in transfers_to_remove.into_iter().rev() {
				if idx < pending.len() {
					pending.remove(idx);
				}
			}
		}

		// Unmark reorged-out transfers from processed_transfers so they can be re-processed
		if !hashes_to_unmark.is_empty() {
			let mut processed = self.processed_transfers.write().await;
			for hash in &hashes_to_unmark {
				processed.remove(hash);
			}
		}

		// Process confirmed and valid transfers
		for transfer in transfers_to_process {
			log::info!(
				target: &self.bifrost_client.get_chain_name(),
				"-[{}] ✅ Standard transfer confirmed and verified: asset={}, seq={}, src_chain={}, dst_chain={}, src_tx={}",
				sub_display_format(SUB_LOG_TARGET),
				transfer.asset_index_hash,
				transfer.sequence_id,
				transfer.src_chain_id,
				transfer.dst_chain_id,
				transfer.src_tx_id,
			);

			self.send_to_socket_relay_handler(
				transfer.src_chain_id,
				transfer.dst_chain_id,
				transfer.socket_message,
				transfer.asset_index_hash,
				transfer.sequence_id,
			)
			.await;
		}
	}

	/// Get block_confirmations for a specific chain.
	fn get_block_confirmations(&self, chain_id: ChainId) -> u64 {
		self.system_clients
			.get(&chain_id)
			.map(|client| client.metadata.block_confirmations)
			.unwrap_or(self.bifrost_client.metadata.block_confirmations)
	}

	/// Send the processed OnFlight message to the appropriate SocketRelayHandler.
	/// - Inbound (External→Bifrost): send to dst_chain (Bifrost)
	/// - Outbound (Bifrost→External): send to src_chain (Bifrost)
	async fn send_to_socket_relay_handler(
		&self,
		src_chain_id: ChainId,
		dst_chain_id: ChainId,
		socket_message: Socket_Message,
		asset_index_hash: H256,
		sequence_id: u128,
	) {
		let bifrost_chain_id = self.bifrost_client.chain_id();

		// Determine target chain based on direction:
		// - Outbound (src == Bifrost): relay tx goes to src_chain, so send to Bifrost's handler
		// - Inbound (dst == Bifrost): relay tx goes to dst_chain, so send to Bifrost's handler
		let is_outbound = src_chain_id == bifrost_chain_id;
		let target_chain_id = if is_outbound { src_chain_id } else { dst_chain_id };

		if let Some(sender) = self.onflight_senders.get(&target_chain_id) {
			let msg = SocketOnflightMessage { socket_message, asset_index_hash, sequence_id };
			if let Err(e) = sender.send(msg) {
				br_primitives::log_and_capture!(
					error,
					&self.bifrost_client.get_chain_name(),
					SUB_LOG_TARGET,
					self.bifrost_client.address().await,
					"❗️ Failed to send OnFlight message to chain {}: {:?}",
					target_chain_id,
					e
				);
			}
		} else {
			log::warn!(
				target: &self.bifrost_client.get_chain_name(),
				"-[{}] No SocketRelayHandler found for chain {}, skipping OnFlight message",
				sub_display_format(SUB_LOG_TARGET),
				target_chain_id,
			);
		}
	}

	/// Query the current block number from a source chain.
	async fn get_src_chain_block_number(&self, src_chain_id: ChainId) -> Result<u64> {
		let client = if self.bifrost_client.get_bitcoin_chain_id() == Some(src_chain_id) {
			&self.bifrost_client
		} else {
			self.system_clients
				.get(&src_chain_id)
				.ok_or_else(|| eyre::eyre!("Source chain client not found: {}", src_chain_id))?
		};
		Ok(client.get_block_number().await?)
	}

	/// Verify that the source transaction still exists on the source chain, succeeded and still
	/// emits `approved` from a socket contract, and return its block number.
	async fn verify_src_transaction(
		&self,
		src_chain_id: ChainId,
		src_tx_id: B256,
		approved: &Socket_Message,
	) -> Result<TxVerificationResult> {
		use alloy::network::ReceiptResponse;

		let client = if self.bifrost_client.get_bitcoin_chain_id() == Some(src_chain_id) {
			&self.bifrost_client
		} else {
			self.system_clients
				.get(&src_chain_id)
				.ok_or_else(|| eyre::eyre!("Source chain client not found: {}", src_chain_id))?
		};

		let Some(receipt) = client.get_transaction_receipt(src_tx_id).await? else {
			return Ok(TxVerificationResult::NotFound);
		};
		let Some(block_number) = receipt.block_number() else {
			return Ok(TxVerificationResult::Valid { block_number: None });
		};
		if !receipt.status() {
			return Ok(TxVerificationResult::Mismatch);
		}

		// The receipt alone does not show what the transaction emitted after a reorg, so read
		// its Socket logs from that block and compare them with the approved message.
		let contracts = &client.protocol_contracts;
		let mut addresses = vec![*contracts.socket.address()];
		addresses.extend(contracts.legacy_socket.as_ref().map(|socket| *socket.address()));
		addresses.extend(contracts.bitcoin_socket.as_ref().map(|socket| *socket.address()));
		let filter = Filter::new()
			.address(addresses)
			.event_signature(Socket::SIGNATURE_HASH)
			.from_block(block_number)
			.to_block(block_number);
		let logs = client.get_logs(&filter).await?;
		Ok(src_logs_verdict(&logs, src_tx_id, approved, block_number))
	}

	/// Get the block number where the transaction was included.
	/// Returns None if transaction not found.
	async fn get_tx_block_number(
		&self,
		src_chain_id: ChainId,
		src_tx_id: B256,
	) -> Result<Option<u64>> {
		use alloy::network::ReceiptResponse;

		let client = if self.bifrost_client.get_bitcoin_chain_id() == Some(src_chain_id) {
			&self.bifrost_client
		} else {
			self.system_clients
				.get(&src_chain_id)
				.ok_or_else(|| eyre::eyre!("Source chain client not found: {}", src_chain_id))?
		};

		// Get the transaction receipt to find the block number
		match client.get_transaction_receipt(src_tx_id).await? {
			Some(receipt) => Ok(receipt.block_number()),
			None => Ok(None),
		}
	}

	/// Recover pending Standard transfers from OnFlightTransfers storage during startup.
	async fn recover_pending_standard_transfers(&self) -> Result<()> {
		use bifrost_runtime::runtime_types::pallet_cccp_relay_queue::TransferOption;

		let best_hash = self.sub_rpc.chain_get_block_hash(None).await?.unwrap_or_default();
		let at = self.sub_client.at_block(subxt::backend::BlockRef::from_hash(best_hash)).await?;
		let storage = at.storage();

		let storage_query = bifrost_runtime::storage().cccp_relay_queue().on_flight_transfers();
		let mut iter = storage.iter(storage_query, ()).await?;

		let mut recovered_count = 0u32;

		while let Some(item) = iter.next().await {
			let kv = item?;
			let transfer_info = kv.value().decode()?;

			// Compute msg_hash from the socket message (msg_hash = keccak256(socket_message))
			let msg_hash = H256(keccak256(&transfer_info.socket_message).0);

			// Only process Standard transfers (all entries in OnFlightTransfers are approved)
			let is_standard = matches!(transfer_info.option, TransferOption::Standard);

			if !is_standard {
				continue;
			}

			// Decode the socket message
			let socket_message = match decode_socket_message(&transfer_info.socket_message) {
				Ok(msg) => msg,
				Err(e) => {
					log::warn!(
						target: &self.bifrost_client.get_chain_name(),
						"-[{}] Failed to decode socket message during recovery: {:?}",
						sub_display_format(SUB_LOG_TARGET),
						e,
					);
					continue;
				},
			};

			let asset_index_hash = H256(socket_message.params.tokenIDX0.0);
			let sequence_id = socket_message.req_id.sequence;
			let src_chain_id = transfer_info.src_chain_id as ChainId;
			let dst_chain_id = Into::<u32>::into(socket_message.ins_code.ChainIndex) as ChainId;
			let src_tx_id = B256::from_slice(&transfer_info.src_tx_id.0);

			// Solana-sourced Standard transfers don't need recovery into the
			// pending block-confirmation queue — they're handled in
			// `process_substrate_block`'s Solana fast-path on the next BFC
			// block (relayed immediately, no source-block wait). Skip them
			// here so we don't trip the same EVM-only `get_tx_block_number`
			// failure that originally stalled them.
			if self.sol_clients.contains_key(&src_chain_id) {
				log::info!(
					target: &self.bifrost_client.get_chain_name(),
					"-[{}] Skipping Solana-sourced Standard transfer during recovery: msg_hash={} (will be relayed by next process_substrate_block tick)",
					sub_display_format(SUB_LOG_TARGET),
					msg_hash,
				);
				continue;
			}

			// Get the actual block number of the transaction from the source chain
			let src_block_number = match self.get_tx_block_number(src_chain_id, src_tx_id).await {
				Ok(Some(block)) => block,
				Ok(None) => {
					log::warn!(
						target: &self.bifrost_client.get_chain_name(),
						"-[{}] Transaction {} not found on chain {} during recovery, skipping",
						sub_display_format(SUB_LOG_TARGET),
						src_tx_id,
						src_chain_id,
					);
					continue;
				},
				Err(e) => {
					log::warn!(
						target: &self.bifrost_client.get_chain_name(),
						"-[{}] Failed to get tx block number for {} on chain {} during recovery: {:?}",
						sub_display_format(SUB_LOG_TARGET),
						src_tx_id,
						src_chain_id,
						e,
					);
					continue;
				},
			};

			log::info!(
				target: &self.bifrost_client.get_chain_name(),
				"-[{}] 🔄 Recovering Standard transfer: msg_hash={}, asset={}, seq={}, src_chain={}, dst_chain={}, src_tx={}, src_block={}",
				sub_display_format(SUB_LOG_TARGET),
				msg_hash,
				asset_index_hash,
				sequence_id,
				src_chain_id,
				dst_chain_id,
				src_tx_id,
				src_block_number,
			);

			let pending_transfer = PendingStandardTransfer {
				socket_message,
				asset_index_hash,
				sequence_id,
				src_chain_id,
				dst_chain_id,
				src_tx_id,
				src_block_number,
				msg_hash,
				unbacked_checks: 0,
			};

			self.pending_standard_transfers.write().await.push(pending_transfer);

			// Mark as processed to avoid re-processing in process_substrate_block
			self.processed_transfers.write().await.insert(msg_hash);

			recovered_count += 1;
		}

		if recovered_count > 0 {
			log::info!(
				target: &self.bifrost_client.get_chain_name(),
				"-[{}] ✅ Recovered {} pending Standard transfers from storage",
				sub_display_format(SUB_LOG_TARGET),
				recovered_count,
			);
		}

		Ok(())
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> BootstrapHandler for SocketOnflightHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_chain_id(&self) -> ChainId {
		self.bifrost_client.metadata.id
	}

	fn bootstrap_shared_data(&self) -> Arc<BootstrapSharedData> {
		self.bootstrap_shared_data.clone()
	}

	async fn bootstrap(&self) -> Result<()> {
		let bootstrap_enabled = self
			.bootstrap_shared_data
			.bootstrap_config
			.as_ref()
			.map(|c| c.is_enabled)
			.unwrap_or(false);

		// Bootstrap enabled: wait until the BootstrapSocketRelay phase has been reached, on the
		// first run only. This ensures RoundUp bootstrap is complete before recovery. The wait is
		// "reached or later" because SocketRelayHandler may leave that phase within one polling
		// interval, and the state machine never returns to it, so a restarted handler must skip
		// the wait entirely.
		if bootstrap_enabled && !self.initial_bootstrap_done.load(Ordering::Acquire) {
			self.wait_for_bootstrap_state_reached(BootstrapState::BootstrapSocketRelay)
				.await?;
		}
		self.initial_bootstrap_done.store(true, Ordering::Release);

		log::info!(
			target: &self.bifrost_client.get_chain_name(),
			"-[{}] 🔄 Recovering pending Standard transfers...",
			sub_display_format(SUB_LOG_TARGET),
		);

		// Always recover pending Standard transfers (regardless of bootstrap setting)
		if let Err(e) = self.recover_pending_standard_transfers().await {
			log::warn!(
				target: &self.bifrost_client.get_chain_name(),
				"-[{}] Failed to recover pending Standard transfers: {:?}",
				sub_display_format(SUB_LOG_TARGET),
				e,
			);
		}

		log::info!(
			target: &self.bifrost_client.get_chain_name(),
			"-[{}] ✅ SocketOnflight bootstrap complete",
			sub_display_format(SUB_LOG_TARGET),
		);

		Ok(())
	}

	async fn get_bootstrap_events(&self) -> Result<Vec<alloy::rpc::types::Log>> {
		Ok(vec![])
	}
}

/// Decode socket message bytes to Socket_Message struct.
fn decode_socket_message(bytes: &[u8]) -> Result<Socket_Message> {
	use alloy::sol_types::sol_data;

	type SocketMessageTuple = (
		(sol_data::FixedBytes<4>, sol_data::Uint<64>, sol_data::Uint<128>), // RequestID
		sol_data::Uint<8>,                                                  // status
		(sol_data::FixedBytes<4>, sol_data::FixedBytes<16>),                // Instruction
		(
			sol_data::FixedBytes<32>,
			sol_data::FixedBytes<32>,
			sol_data::Address,
			sol_data::Address,
			sol_data::Uint<256>,
			sol_data::Bytes,
		), // Params
	);

	let decoded = <SocketMessageTuple as SolType>::abi_decode(bytes)
		.map_err(|e| eyre::eyre!("Failed to decode socket message: {}", e))?;

	let (req_id_tuple, status, ins_code_tuple, params_tuple) = decoded;

	let req_id = RequestID {
		ChainIndex: req_id_tuple.0.into(),
		round_id: req_id_tuple.1.try_into().unwrap_or(0),
		sequence: req_id_tuple.2,
	};

	let ins_code =
		Instruction { ChainIndex: ins_code_tuple.0.into(), RBCmethod: ins_code_tuple.1.into() };

	let params = Task_Params {
		tokenIDX0: params_tuple.0,
		tokenIDX1: params_tuple.1,
		refund: params_tuple.2,
		to: params_tuple.3,
		amount: params_tuple.4,
		variants: params_tuple.5.into(),
	};

	Ok(Socket_Message { req_id, status: status.try_into().unwrap_or(0), ins_code, params })
}

/// What the Socket logs found in the source transaction's block say about the approval.
fn src_logs_verdict(
	logs: &[Log],
	src_tx_id: B256,
	approved: &Socket_Message,
	block_number: u64,
) -> TxVerificationResult {
	let mut tx_logs = logs.iter().filter(|log| log.transaction_hash == Some(src_tx_id)).peekable();
	// a successful request always emits a Socket log: none visible is an indexing lag, not
	// evidence against the approval
	if tx_logs.peek().is_none() {
		return TxVerificationResult::LogsNotVisible;
	}
	if tx_logs.any(|log| {
		log.log_decode::<Socket>()
			.is_ok_and(|socket| socket.inner.data.msg == *approved)
	}) {
		TxVerificationResult::Valid { block_number: Some(block_number) }
	} else {
		TxVerificationResult::Mismatch
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use alloy::{
		primitives::{Address, Bytes, LogData, U256, address},
		rpc::types::Log,
	};

	fn message() -> Socket_Message {
		Socket_Message {
			req_id: RequestID {
				ChainIndex: [0, 0, 0x0b, 0xfc].into(),
				round_id: 677,
				sequence: 3446,
			},
			status: 1,
			ins_code: Instruction {
				ChainIndex: [0, 0, 0x0b, 0xfc].into(),
				RBCmethod: [3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].into(),
			},
			params: Task_Params {
				tokenIDX0: B256::repeat_byte(1),
				tokenIDX1: B256::repeat_byte(2),
				refund: address!("0x24d0fff5601e50647f791607b1c2b6c1e0360326"),
				to: Address::repeat_byte(3),
				amount: U256::from(10u64).pow(U256::from(18)),
				variants: Bytes::from_static(&[0xab, 0xcd]),
			},
		}
	}

	/// The approved message (pallet storage bytes, as SocketQueuePoller submits them) and the
	/// source chain's Socket log must decode to equal structs, or every Standard transfer would
	/// be treated as a mismatch and never relayed.
	#[test]
	fn stored_and_logged_messages_compare_equal() {
		let msg = message();
		let stored = decode_socket_message(&Vec::<u8>::from(msg.clone()));
		let log = Log {
			inner: alloy::primitives::Log {
				address: Address::ZERO,
				data: LogData::from(&Socket { msg: msg.clone() }),
			},
			..Default::default()
		};
		let logged = log.log_decode::<Socket>().unwrap().inner.data.msg;

		assert_eq!(stored.unwrap(), logged);
		let mut other = msg;
		other.req_id.sequence += 1;
		assert_ne!(logged, other);
	}

	fn socket_log(tx: B256, msg: &Socket_Message) -> Log {
		Log {
			inner: alloy::primitives::Log {
				address: Address::ZERO,
				data: LogData::from(&Socket { msg: msg.clone() }),
			},
			transaction_hash: Some(tx),
			..Default::default()
		}
	}

	#[test]
	fn source_logs_decide_between_relay_retry_and_reject() {
		let (tx, other_tx) = (B256::repeat_byte(1), B256::repeat_byte(2));
		let approved = message();
		let mut resequenced = approved.clone();
		resequenced.req_id.sequence += 1;

		// the approved message is there
		assert!(matches!(
			src_logs_verdict(&[socket_log(tx, &approved)], tx, &approved, 7),
			TxVerificationResult::Valid { block_number: Some(7) }
		));
		// nothing of this transaction is visible yet (lagging log index): retry, not reject
		assert!(matches!(
			src_logs_verdict(&[], tx, &approved, 7),
			TxVerificationResult::LogsNotVisible
		));
		assert!(matches!(
			src_logs_verdict(&[socket_log(other_tx, &approved)], tx, &approved, 7),
			TxVerificationResult::LogsNotVisible
		));
		// re-mined behind another request: the same transaction now carries another sequence
		assert!(matches!(
			src_logs_verdict(&[socket_log(tx, &resequenced)], tx, &approved, 7),
			TxVerificationResult::Mismatch
		));
	}
}
