use std::sync::Arc;

use alloy::{
	network::Network,
	primitives::{B256, ChainId, keccak256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
	rpc::types::{Filter, Log},
	sol_types::SolEvent,
};
use eyre::Result;
use subxt::utils::eth::AccountId20;
use subxt::{OnlineClient, rpcs::LegacyRpcMethods};
use tokio::sync::broadcast::Receiver;
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use br_primitives::{
	bootstrap::BootstrapSharedData,
	constants::{cli::DEFAULT_BOOTSTRAP_ROUND_OFFSET, config::BOOTSTRAP_BLOCK_CHUNK_SIZE},
	contracts::socket::{Socket_Struct::Socket_Message, SocketContract::Socket},
	eth::{BootstrapState, SocketEventStatus},
	substrate::{
		CustomConfig, FinalizePollSubmission, OnFlightPollSubmission, bifrost_runtime,
		create_rpc_client,
	},
	tx::{
		FinalizePollMetadata, OnFlightPollMetadata, XtRequest, XtRequestMessage, XtRequestMetadata,
		XtRequestSender,
	},
	utils::sub_display_format,
};

use crate::eth::{
	EthClient,
	events::EventMessage,
	traits::{BootstrapHandler, Handler, SocketMessageSizeGuard},
};

const SUB_LOG_TARGET: &str = "socket-queue-poller";

/// The essential task that handles CCCP relay queue polling.
///
/// This handler listens for Socket events and submits on-flight poll transactions
/// to the cccp-relay-queue pallet for cross-chain transfer approval.
pub struct SocketQueuePoller<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	/// The `EthClient` to interact with the connected blockchain.
	pub client: Arc<EthClient<F, P, N>>,
	/// The Bifrost client for on-chain queries.
	pub bifrost_client: Arc<EthClient<F, P, N>>,
	/// The substrate client for storage queries.
	sub_client: OnlineClient<CustomConfig>,
	/// The legacy RPC methods for querying best block.
	sub_rpc: LegacyRpcMethods<subxt::config::RpcConfigFor<CustomConfig>>,
	/// The unsigned transaction message sender.
	xt_request_sender: Arc<XtRequestSender>,
	/// The receiver that consumes new events from the block channel.
	event_stream: BroadcastStream<EventMessage>,
	/// The bootstrap shared data.
	bootstrap_shared_data: Arc<BootstrapSharedData>,
}

impl<F, P, N: Network> SocketQueuePoller<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	pub async fn new(
		client: Arc<EthClient<F, P, N>>,
		bifrost_client: Arc<EthClient<F, P, N>>,
		sub_client: OnlineClient<CustomConfig>,
		sub_rpc_url: String,
		xt_request_sender: Arc<XtRequestSender>,
		event_receiver: Receiver<EventMessage>,
		bootstrap_shared_data: Arc<BootstrapSharedData>,
	) -> Result<Self> {
		let rpc_client = create_rpc_client(&sub_rpc_url).await?;
		let sub_rpc =
			LegacyRpcMethods::<subxt::config::RpcConfigFor<CustomConfig>>::new(rpc_client);

		Ok(Self {
			client,
			bifrost_client,
			sub_client,
			sub_rpc,
			xt_request_sender,
			event_stream: BroadcastStream::new(event_receiver),
			bootstrap_shared_data,
		})
	}

	/// Check if this is an inbound transfer (external chain -> Bifrost).
	fn is_inbound(&self, dst_chain_id: ChainId) -> bool {
		dst_chain_id == self.bifrost_client.chain_id()
	}

	/// Extract asset_index_hash from socket message params.
	fn get_asset_index_hash(&self, msg: &Socket_Message) -> B256 {
		msg.params.tokenIDX0
	}

	/// Extract sequence ID from socket message.
	fn get_sequence_id(&self, msg: &Socket_Message) -> u128 {
		msg.req_id.sequence
	}

	/// Extract source chain ID from socket message.
	fn get_src_chain_id(&self, msg: &Socket_Message) -> ChainId {
		Into::<u32>::into(msg.req_id.ChainIndex) as ChainId
	}

	/// Extract destination chain ID from socket message.
	fn get_dst_chain_id(&self, msg: &Socket_Message) -> ChainId {
		Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId
	}

	/// Check if this relayer should skip voting for an on-flight poll.
	///
	/// Returns `true` if should skip (transfer already exists in OnFlightTransfers or FinalizedTransfers).
	/// Returns `false` if transfer is new or still in PendingTransfers (voting in progress).
	async fn should_skip_on_flight_poll(
		&self,
		msg_hash: subxt::utils::H256,
		src_tx_id: subxt::utils::H256,
	) -> Result<bool> {
		// Query at best block (including unfinalized) instead of latest finalized
		let best_hash = self.sub_rpc.chain_get_block_hash(None).await?.unwrap_or_default();
		let at = self.sub_client.at_block(subxt::backend::BlockRef::from_hash(best_hash)).await?;
		let storage = at.storage();

		// Check if already in OnFlightTransfers (approved)
		let on_flight = storage
			.try_fetch(
				bifrost_runtime::storage().cccp_relay_queue().on_flight_transfers(),
				(msg_hash,),
			)
			.await?;
		if on_flight.is_some() {
			return Ok(true);
		}

		// Check if already in FinalizedTransfers (finalized)
		let finalized = storage
			.try_fetch(
				bifrost_runtime::storage().cccp_relay_queue().finalized_transfers(),
				(msg_hash,),
			)
			.await?;
		if finalized.is_some() {
			return Ok(true);
		}

		// Check if already voted for this transfer
		if let Some(sv) = storage
			.try_fetch(
				bifrost_runtime::storage().cccp_relay_queue().pending_transfers(),
				(msg_hash, src_tx_id),
			)
			.await?
		{
			let pending = sv.decode()?;
			let voter = AccountId20(self.client.address().await.0.0);
			if pending.on_flight_voters.0.iter().any(|v| v == &voter) {
				return Ok(true);
			}
		}

		// Transfer is either new or still in PendingTransfers - should vote
		Ok(false)
	}

	async fn should_skip_finalize_poll(&self, msg_hash: subxt::utils::H256) -> Result<bool> {
		let best_hash = self.sub_rpc.chain_get_block_hash(None).await?.unwrap_or_default();
		let at = self.sub_client.at_block(subxt::backend::BlockRef::from_hash(best_hash)).await?;
		let storage = at.storage();

		// Check if already in FinalizedTransfers
		let finalized = storage
			.try_fetch(
				bifrost_runtime::storage().cccp_relay_queue().finalized_transfers(),
				(msg_hash,),
			)
			.await?;
		if finalized.is_some() {
			return Ok(true);
		}

		// Check if already voted for this transfer
		if let Some(sv) = storage
			.try_fetch(
				bifrost_runtime::storage().cccp_relay_queue().on_flight_transfers(),
				(msg_hash,),
			)
			.await?
		{
			let on_flight = sv.decode()?;
			let voter = AccountId20(self.client.address().await.0.0);
			if on_flight.finalization_voters.0.iter().any(|v| v == &voter) {
				return Ok(true);
			}
		}

		Ok(false)
	}

	/// Process a confirmed Socket event log.
	async fn process_confirmed_log(&self, log: &Log, _is_bootstrap: bool) -> Result<()> {
		// every action below is a signed vote; an unselected relayer (zero default address) has
		// no signer to vote with
		if self.client.address().await.is_zero() {
			return Ok(());
		}

		match log.log_decode::<Socket>() {
			Ok(decoded_log) => {
				let msg = decoded_log.inner.data.msg.clone();

				if self.exceeds_max_socket_message_bytes(&msg, SUB_LOG_TARGET).await? {
					return Ok(());
				}

				// the contracts never emit an unknown status; skip it rather than panic the task
				let Ok(status) = SocketEventStatus::try_from(msg.status) else {
					log::warn!(
						target: &self.client.get_chain_name(),
						"-[{}] ⚠️  Skipping Socket log with unknown status {} (tx: {:?})",
						sub_display_format(SUB_LOG_TARGET),
						msg.status,
						log.transaction_hash,
					);
					return Ok(());
				};

				let asset_index_hash = self.get_asset_index_hash(&msg);
				let sequence_id = self.get_sequence_id(&msg);
				let src_chain_id = self.get_src_chain_id(&msg);
				let dst_chain_id = self.get_dst_chain_id(&msg);
				let is_inbound = self.is_inbound(dst_chain_id);
				let src_tx_id = log.transaction_hash.unwrap_or_default();

				if self.client.is_asset_migrated_to_n_rail(&msg, log.address(), is_inbound).await? {
					br_primitives::log_and_capture!(
						warn,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						self.client.address().await,
						"⚠️  Ignoring L-Socket event: asset migrated to N-Vault (asset={}, seq={}, tx={:?})",
						msg.params.tokenIDX0,
						sequence_id,
						log.transaction_hash,
					);
					return Ok(());
				}

				match status {
					SocketEventStatus::Requested => {
						self.process_requested(
							msg,
							is_inbound,
							sequence_id,
							src_chain_id,
							dst_chain_id,
							asset_index_hash,
							src_tx_id,
						)
						.await?;
					},
					SocketEventStatus::Committed | SocketEventStatus::Rollbacked => {
						self.process_finalized(
							msg,
							is_inbound,
							sequence_id,
							src_chain_id,
							dst_chain_id,
							status,
						)
						.await?;
					},
					SocketEventStatus::Accepted => {
						// Bitcoin inbound transfers use Accepted as the final status instead of
						// Committed, since there is no way to record a committed state on the
						// Bitcoin side. Treat as finalized (committed) for BTC inbound only.
						if let Some(bitcoin_chain_id) = self.bifrost_client.get_bitcoin_chain_id() {
							if src_chain_id == bitcoin_chain_id {
								self.process_finalized(
									msg,
									is_inbound,
									sequence_id,
									src_chain_id,
									dst_chain_id,
									status,
								)
								.await?;
							}
						}
					},
					_ => {
						// Ignore other statuses
					},
				}
			},
			Err(error) => {
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Failed to decode Socket event: {:?}",
					error
				);
			},
		}

		Ok(())
	}

	/// Process REQUESTED status - submit on_flight_poll.
	async fn process_requested(
		&self,
		msg: Socket_Message,
		is_inbound: bool,
		sequence_id: u128,
		src_chain_id: ChainId,
		dst_chain_id: ChainId,
		asset_index_hash: B256,
		src_tx_id: B256,
	) -> Result<()> {
		// Compute msg_hash for storage lookup
		let encoded_msg: Vec<u8> = msg.clone().into();
		let msg_hash = subxt::utils::H256(keccak256(&encoded_msg).0);

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] 📨 Socket event detected: {} seq={}, asset={}, {} -> {}, tx={}, msg_hash={}",
			sub_display_format(SUB_LOG_TARGET),
			if is_inbound { "Inbound" } else { "Outbound" },
			sequence_id,
			asset_index_hash,
			src_chain_id,
			dst_chain_id,
			src_tx_id,
			msg_hash,
		);

		// Query OnFlightTransfers storage to check current state
		// Storage key: msg_hash (keccak256 of socket message)
		// Skip if transfer already exists in OnFlightTransfers
		if self
			.should_skip_on_flight_poll(msg_hash, subxt::utils::H256(src_tx_id.0))
			.await?
		{
			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] Transfer already processed (OnFlight), skipping: msg_hash={}",
				sub_display_format(SUB_LOG_TARGET),
				msg_hash,
			);
			return Ok(());
		}

		let metadata =
			OnFlightPollMetadata::new(is_inbound, sequence_id, src_chain_id, dst_chain_id);

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] 🚀 Submitting on-flight poll: {}",
			sub_display_format(SUB_LOG_TARGET),
			metadata,
		);

		self.submit_on_flight_poll(encoded_msg, metadata, src_tx_id).await
	}

	/// Process COMMITTED/ROLLBACKED status - submit finalize_poll.
	async fn process_finalized(
		&self,
		msg: Socket_Message,
		is_inbound: bool,
		sequence_id: u128,
		src_chain_id: ChainId,
		dst_chain_id: ChainId,
		status: SocketEventStatus,
	) -> Result<()> {
		let is_committed =
			matches!(status, SocketEventStatus::Committed | SocketEventStatus::Accepted);

		let encoded_msg: Vec<u8> = msg.clone().into();
		// The pallet keys all transfer storage entries by the hash of the
		// Requested-status message. Reset status to Requested (1) before
		// hashing so storage lookups in should_skip_finalize_poll match.
		let mut requested_msg = msg.clone();
		requested_msg.status = 1; // SocketEventStatus::Requested
		let msg_hash = subxt::utils::H256(keccak256(&Vec::<u8>::from(requested_msg)).0);

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] 📨 Socket {} event detected: {} seq={}, {} -> {}",
			sub_display_format(SUB_LOG_TARGET),
			if is_committed { "Committed" } else { "Rollbacked" },
			if is_inbound { "Inbound" } else { "Outbound" },
			sequence_id,
			src_chain_id,
			dst_chain_id,
		);

		if self.should_skip_finalize_poll(msg_hash).await? {
			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] Transfer already processed (Finalized), skipping: msg_hash={}",
				sub_display_format(SUB_LOG_TARGET),
				msg_hash,
			);
			return Ok(());
		}

		let metadata = FinalizePollMetadata::new(
			is_inbound,
			sequence_id,
			src_chain_id,
			dst_chain_id,
			is_committed,
		);

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] 🏁 Submitting finalize poll: {}",
			sub_display_format(SUB_LOG_TARGET),
			metadata,
		);

		self.submit_finalize_poll(encoded_msg, metadata).await
	}

	/// Check if the log is from the target Socket contract.
	#[inline]
	fn is_target_contract(&self, log: &Log) -> bool {
		let addr = log.address();
		let contracts = &self.client.protocol_contracts;
		addr == *contracts.socket.address()
			|| contracts.legacy_socket.as_ref().is_some_and(|ls| addr == *ls.address())
			|| contracts.bitcoin_socket.as_ref().is_some_and(|bs| addr == *bs.address())
	}

	/// Check if the log topic matches Socket event signature.
	#[inline]
	fn is_target_event(&self, topic: Option<&B256>) -> bool {
		match topic {
			Some(topic) => topic == &Socket::SIGNATURE_HASH,
			None => false,
		}
	}

	/// Submit on_flight_poll extrinsic to the cccp-relay-queue pallet.
	async fn submit_on_flight_poll(
		&self,
		encoded_msg: Vec<u8>,
		metadata: OnFlightPollMetadata,
		src_tx_id: B256,
	) -> Result<()> {
		use subxt::ext::codec::Encode;

		let src_tx_id_h256 = subxt::utils::H256(src_tx_id.0);

		// Compute msg_hash = keccak256(encoded_msg)
		let msg_hash = subxt::utils::H256(keccak256(&encoded_msg).0);

		// Node expects: keccak256("OnFlightPoll") + SCALE_encode((msg, msg_hash, src_tx_id))
		let prefix = keccak256("OnFlightPoll".as_bytes());
		let encoded_data = (&encoded_msg, &msg_hash, &src_tx_id_h256).encode();
		let message_to_sign = [prefix.as_slice(), &encoded_data].concat();
		let signature = self.client.sign_message(&message_to_sign).await?.into();

		let call =
			XtRequest::OnFlightPoll(bifrost_runtime::tx().cccp_relay_queue().on_flight_poll(
				OnFlightPollSubmission {
					authority_id: AccountId20(self.client.address().await.0.0),
					msg: encoded_msg.into(),
					msg_hash,
					src_tx_id: src_tx_id_h256,
				},
				signature,
			));

		match self
			.xt_request_sender
			.send(XtRequestMessage::new(call, XtRequestMetadata::OnFlightPoll(metadata.clone())))
		{
			Ok(_) => log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] 🔖 Request unsigned transaction: {}",
				sub_display_format(SUB_LOG_TARGET),
				metadata
			),
			Err(error) => {
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Failed to send unsigned transaction: {}, Error: {}",
					metadata,
					error
				);
			},
		}

		Ok(())
	}

	/// Submit finalize_poll extrinsic to the cccp-relay-queue pallet.
	async fn submit_finalize_poll(
		&self,
		encoded_msg: Vec<u8>,
		metadata: FinalizePollMetadata,
	) -> Result<()> {
		// Node expects: keccak256("FinalizePoll") + msg (raw bytes, NOT SCALE encoded!)
		let prefix = keccak256("FinalizePoll".as_bytes());
		let message_to_sign = [prefix.as_slice(), &encoded_msg].concat();
		let signature = self.client.sign_message(&message_to_sign).await?.into();

		let call = XtRequest::FinalizePoll(bifrost_runtime::tx().cccp_relay_queue().finalize_poll(
			FinalizePollSubmission {
				authority_id: AccountId20(self.client.address().await.0.0),
				msg: encoded_msg.into(),
			},
			signature,
		));

		match self
			.xt_request_sender
			.send(XtRequestMessage::new(call, XtRequestMetadata::FinalizePoll(metadata.clone())))
		{
			Ok(_) => log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] 🔖 Request unsigned transaction: {}",
				sub_display_format(SUB_LOG_TARGET),
				metadata
			),
			Err(error) => {
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Failed to send unsigned transaction: {}, Error: {}",
					metadata,
					error
				);
			},
		}

		Ok(())
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> Handler for SocketQueuePoller<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	async fn run(&mut self) -> Result<()> {
		// Run bootstrap to catch up on historical Requested/Committed/Rollbacked events
		let should_bootstrap = self.is_before_bootstrap_state(BootstrapState::NormalStart).await;
		if should_bootstrap {
			self.bootstrap().await?;
		}
		self.wait_for_all_chains_bootstrapped().await?;

		while let Some(item) = self.event_stream.next().await {
			let msg = match item {
				Ok(msg) => msg,
				// overwritten messages cannot be replayed: report the loss and go on
				Err(lagged) => {
					br_primitives::log_and_capture!(
						warn,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						self.client.address().await,
						"⚠️  Socket event stream {:?}, those events are not polled",
						lagged
					);
					continue;
				},
			};
			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] 📦 Imported #{:?} with target logs({:?})",
				sub_display_format(SUB_LOG_TARGET),
				msg.block_number,
				msg.event_logs.len(),
			);

			for log in &msg.event_logs {
				if !self.is_target_contract(log) || !self.is_target_event(log.topic0()) {
					continue;
				}
				// retried, then skipped alone: an error used to end run() and drop the rest of
				// the batch, which a restarted run() (past bootstrap) never fetches again
				if let Err(error) =
					crate::retry_default(|| self.process_confirmed_log(log, false)).await
				{
					br_primitives::log_and_capture!(
						error,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						self.client.address().await,
						"❗️ Skipping Socket log (tx: {:?}) after retries: {:?}",
						log.transaction_hash,
						error
					);
				}
			}
		}

		Ok(())
	}

	async fn process_confirmed_log(&self, log: &Log, is_bootstrap: bool) -> Result<()> {
		self.process_confirmed_log(log, is_bootstrap).await
	}

	#[inline]
	fn is_target_contract(&self, log: &Log) -> bool {
		self.is_target_contract(log)
	}

	#[inline]
	fn is_target_event(&self, topic: Option<&B256>) -> bool {
		self.is_target_event(topic)
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> BootstrapHandler for SocketQueuePoller<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_chain_id(&self) -> ChainId {
		self.client.chain_id()
	}

	fn bootstrap_shared_data(&self) -> Arc<BootstrapSharedData> {
		self.bootstrap_shared_data.clone()
	}

	async fn bootstrap(&self) -> Result<()> {
		// Wait for BootstrapSocketRelayQueue phase
		self.wait_for_bootstrap_state(BootstrapState::BootstrapSocketRelayQueue).await?;

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] ⚙️  [Bootstrap mode] Starting SocketQueuePoller bootstrap...",
			sub_display_format(SUB_LOG_TARGET),
		);

		let logs = self.get_bootstrap_events().await?;
		let total_logs = logs.len();

		for log in logs {
			if let Err(e) = self.process_confirmed_log(&log, true).await {
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Error processing bootstrap log: {:?}",
					e
				);
			}
		}

		// Transition to BootstrapSocketRelay for SocketRelayHandler
		self.set_bootstrap_state(BootstrapState::BootstrapSocketRelay).await;
		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] ⚙️  [Bootstrap mode] BootstrapSocketRelayQueue → BootstrapSocketRelay (processed {} events)",
			sub_display_format(SUB_LOG_TARGET),
			total_logs,
		);

		Ok(())
	}

	async fn get_bootstrap_events(&self) -> Result<Vec<Log>> {
		let mut logs = vec![];

		if let Some(bootstrap_config) = &self.bootstrap_shared_data.bootstrap_config {
			// Get round info from Bifrost chain for calculating bootstrap offset
			let round_info = if self.client.metadata.is_native {
				self.client.protocol_contracts.authority.round_info().call().await?
			} else {
				// Bifrost client should always have authority contract
				self.bifrost_client.protocol_contracts.authority.round_info().call().await?
			};

			let bootstrap_offset_height = self
				.client
				.get_bootstrap_offset_height_based_on_block_time(
					bootstrap_config.round_offset.unwrap_or(DEFAULT_BOOTSTRAP_ROUND_OFFSET),
					round_info,
				)
				.await?;

			let latest_block_number = self.client.get_block_number().await?;
			let mut from_block = latest_block_number.saturating_sub(bootstrap_offset_height);
			let to_block = latest_block_number;

			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] ⚙️  [Bootstrap mode] Fetching Socket events from block {} to {}",
				sub_display_format(SUB_LOG_TARGET),
				from_block,
				to_block,
			);

			// Split into smaller chunks to avoid RPC limits
			while from_block <= to_block {
				let chunk_to_block =
					std::cmp::min(from_block + BOOTSTRAP_BLOCK_CHUNK_SIZE - 1, to_block);

				let contracts = &self.client.protocol_contracts;
				let mut addresses = vec![*contracts.socket.address()];
				if let Some(ls) = &contracts.legacy_socket {
					addresses.push(*ls.address());
				}
				if let Some(bs) = &contracts.bitcoin_socket {
					addresses.push(*bs.address());
				}
				let filter = Filter::new()
					.address(addresses)
					.event_signature(Socket::SIGNATURE_HASH)
					.from_block(from_block)
					.to_block(chunk_to_block);
				let target_logs_chunk = self.client.get_logs(&filter).await?;
				logs.extend(target_logs_chunk);

				from_block = chunk_to_block + 1;
			}

			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] ⚙️  [Bootstrap mode] Found {} Socket events for queue poller",
				sub_display_format(SUB_LOG_TARGET),
				logs.len(),
			);

			// Cache the fetched logs so SocketRelayHandler can reuse them without
			// issuing a duplicate eth_getLogs for the same block range.
			self.bootstrap_shared_data
				.set_bootstrap_socket_logs(self.client.chain_id(), to_block, logs.clone())
				.await;
		}

		Ok(logs)
	}
}

impl<F, P, N: Network> SocketMessageSizeGuard for SocketQueuePoller<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn sub_client(&self) -> &OnlineClient<CustomConfig> {
		&self.sub_client
	}

	fn chain_name(&self) -> String {
		self.client.get_chain_name()
	}
}
