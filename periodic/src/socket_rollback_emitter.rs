use alloy::{
	consensus::BlockHeader as _,
	network::{BlockResponse, Network},
	primitives::{Address, ChainId, FixedBytes, U256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
};
use cron::Schedule;
use eyre::Result;
use sc_service::SpawnTaskHandle;
use std::{collections::BTreeMap, str::FromStr, sync::Arc};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use br_client::eth::{ClientMap, EthClient, send_transaction, traits::SocketRelayBuilder};
use br_primitives::{
	constants::{
		errors::{INVALID_BIFROST_NATIVENESS, INVALID_PERIODIC_SCHEDULE},
		schedule::{ROLLBACK_CHECK_MINIMUM_INTERVAL, ROLLBACK_CHECK_SCHEDULE},
	},
	contracts::socket::Socket_Struct::{
		Poll_Submit, RequestID, RequestInfo, Signatures, Socket_Message,
	},
	eth::{RelayDirection, SocketEventStatus},
	periodic::{RawRequestID, RollbackableMessage},
	tx::RollbackMetadata,
	utils::sub_display_format,
};

use crate::traits::PeriodicWorker;

const SUB_LOG_TARGET: &str = "rollback-emitter";

/// The essential task that handles `Socket` event rollbacks.
/// This only handles requests that are relayed to the target client.
/// (`client` and `tx_request_sender` are connected to the same chain)
pub struct SocketRollbackEmitter<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// The `EthClient` to interact with the connected blockchain.
	pub client: Arc<EthClient<F, P, N>>,
	/// The entire clients instantiated in the system. <chain_id, Arc<EthClient>>
	system_clients: Arc<ClientMap<F, P, N>>,
	/// The receiver connected to the socket rollback channel.
	rollback_receiver: UnboundedReceiver<Socket_Message>,
	/// The local storage saving emitted `Socket` event messages.
	/// Keyed by `(sequence, tokenIDX0)` so that requests with the same sequence number but
	/// different assets (which may live on different contracts, L-Socket vs N-Socket) are
	/// stored as distinct entries.
	rollback_msgs: BTreeMap<(RawRequestID, FixedBytes<32>), RollbackableMessage>,
	/// The time schedule that represents when to check heartbeat pulsed.
	schedule: Schedule,
	/// The handle to spawn tasks.
	handle: SpawnTaskHandle,
	/// Whether to enable debug mode.
	debug_mode: bool,
}

impl<F, P, N: Network> SocketRollbackEmitter<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	/// Instantiates a new `SocketRollbackEmitter`.
	pub fn new(
		client: Arc<EthClient<F, P, N>>,
		system_clients: Arc<ClientMap<F, P, N>>,
		handle: SpawnTaskHandle,
		debug_mode: bool,
	) -> (Self, Arc<UnboundedSender<Socket_Message>>) {
		let (sender, rollback_receiver) = mpsc::unbounded_channel::<Socket_Message>();

		(
			Self {
				client,
				system_clients,
				rollback_receiver,
				rollback_msgs: BTreeMap::new(),
				schedule: Schedule::from_str(ROLLBACK_CHECK_SCHEDULE)
					.expect(INVALID_PERIODIC_SCHEDULE),
				handle,
				debug_mode,
			},
			Arc::new(sender),
		)
	}

	/// Verifies whether the given socket message has been executed.
	///
	/// The src and dst checks are independent so that messages whose source
	/// chain isn't in `system_clients` (e.g., a Solana source, served via the
	/// separate `sol_clients` map elsewhere) can still be marked executed on
	/// the strength of the dst-side terminal status alone. Otherwise
	/// Solana-sourced relays would forever fail the `(Some, Some)` match,
	/// stay in the rollback queue, and trip `try_rollback` after the timeout
	/// — sending a spurious `Rollback(Inbound-Failed-*)` for a transfer that
	/// already completed successfully on the dst chain.
	async fn is_request_executed(&self, socket_msg: &Socket_Message) -> Result<bool> {
		let src_chain_id = Into::<u32>::into(socket_msg.req_id.ChainIndex) as ChainId;
		let dst_chain_id = Into::<u32>::into(socket_msg.ins_code.ChainIndex) as ChainId;

		// Resolve which contract (L-Socket or N-Socket) owns this asset on each chain.
		// `src` is treated as the local perspective (tokenIDX0 is that chain's own asset index),
		// `dst` as the remote perspective (tokenIDX0 needs `remote_asset_pair` mapping there).
		// Chains without a legacy socket (e.g. Bifrost) always resolve to the single N-Socket.
		let Some(src_client) = self.system_clients.get(&src_chain_id) else {
			return Ok(false);
		};
		let Some(dst_client) = self.system_clients.get(&dst_chain_id) else {
			return Ok(false);
		};
		let src_socket_address =
			src_client.resolve_socket_address(socket_msg.params.tokenIDX0, true).await?;
		let dst_socket_address =
			dst_client.resolve_socket_address(socket_msg.params.tokenIDX0, false).await?;

		let src_request = self
			.get_socket_request(&socket_msg.req_id, src_chain_id, src_socket_address)
			.await?;
		let dst_request = self
			.get_socket_request(&socket_msg.req_id, dst_chain_id, dst_socket_address)
			.await?;

		// src-side terminal: Committed/Rollbacked closes the round trip
		// unambiguously. Skipped when src isn't queryable here.
		if let Some(src_request) = src_request {
			let src_status = SocketEventStatus::try_from(&src_request.field[0])?;
			match src_status {
				SocketEventStatus::Committed | SocketEventStatus::Rollbacked => return Ok(true),
				_ => (),
			}
		}

		// dst-side terminal: Inbound has 4 terminal statuses (the relayer
		// stops voting at any of them), Outbound has 2.
		if let Some(dst_request) = dst_request {
			let dst_status = SocketEventStatus::try_from(&dst_request.field[0])?;
			if self.is_inbound_sequence(dst_chain_id) {
				match dst_status {
					SocketEventStatus::Executed
					| SocketEventStatus::Reverted
					| SocketEventStatus::Accepted
					| SocketEventStatus::Rejected => return Ok(true),
					_ => (),
				}
			} else {
				match dst_status {
					SocketEventStatus::Executed | SocketEventStatus::Reverted => return Ok(true),
					_ => (),
				}
			}
		}
		Ok(false)
	}

	/// Verifies whether the socket event is an inbound sequence.
	fn is_inbound_sequence(&self, dst_chain_id: ChainId) -> bool {
		if let Some(client) = self.system_clients.get(&dst_chain_id) {
			return matches!(client.metadata.if_destination_chain, RelayDirection::Inbound);
		}
		false
	}

	/// Verifies whether a certain socket message has been waited for at least the required minimum time.
	fn is_request_timeout(&self, timeout_started_at: u64, current_timestamp: u64) -> bool {
		if current_timestamp.saturating_sub(timeout_started_at) >= ROLLBACK_CHECK_MINIMUM_INTERVAL {
			return true;
		}
		false
	}

	/// Get the current state of the socket request on the target chain, querying whichever
	/// contract (L-Socket or N-Socket) matches the already-resolved `socket_address`.
	async fn get_socket_request(
		&self,
		req_id: &RequestID,
		chain_id: ChainId,
		socket_address: Address,
	) -> Result<Option<RequestInfo>> {
		if let Some(client) = self.system_clients.get(&chain_id) {
			let request = if let Some(legacy_socket) = &client.protocol_contracts.legacy_socket {
				if socket_address == *legacy_socket.address() {
					legacy_socket.get_request(req_id.clone()).call().await?
				} else {
					client.protocol_contracts.socket.get_request(req_id.clone()).call().await?
				}
			} else {
				client.protocol_contracts.socket.get_request(req_id.clone()).call().await?
			};
			return Ok(Some(request));
		}
		Ok(None)
	}

	/// Tries to rollback the given socket message.
	async fn try_rollback(&self, socket_msg: &Socket_Message) -> Result<()> {
		let status = SocketEventStatus::try_from(socket_msg.status)?;
		match status {
			SocketEventStatus::Requested => self.try_rollback_inbound(socket_msg).await,
			SocketEventStatus::Accepted => self.try_rollback_outbound(socket_msg).await?,
			_ => return Err(eyre::eyre!("cannot roll back a {status:?} socket message")),
		}

		Ok(())
	}

	/// Tries to rollback the given inbound socket message.
	async fn try_rollback_inbound(&self, socket_msg: &Socket_Message) {
		let mut submit_sig = socket_msg.clone();
		submit_sig.status = SocketEventStatus::Failed.into();
		let tx_request = self.build_poll_request(submit_sig.clone(), Signatures::default());

		let metadata = RollbackMetadata::new(
			true,
			SocketEventStatus::Failed,
			socket_msg.req_id.sequence,
			Into::<u32>::into(socket_msg.req_id.ChainIndex) as ChainId,
			Into::<u32>::into(socket_msg.ins_code.ChainIndex) as ChainId,
		);

		// transaction executed on Bifrost so no random delay required.
		// due to majority checks, higher gas coefficient required.
		self.request_send_transaction(tx_request, metadata);
	}

	/// Tries to rollback the given outbound socket message.
	async fn try_rollback_outbound(&self, socket_msg: &Socket_Message) -> Result<()> {
		// `submit_sig` is the state changed socket message that will be passed.
		// `socket_msg` is the origin message that will be used for signature builds.
		let mut submit_sig = socket_msg.clone();
		submit_sig.status = SocketEventStatus::Rejected.into();

		let tx_request = self
			.client
			.protocol_contracts
			.socket
			.poll(Poll_Submit {
				msg: submit_sig.clone(),
				sigs: self.get_sorted_signatures(socket_msg.clone()).await?,
				option: U256::default(),
			})
			.into_transaction_request();

		let metadata = RollbackMetadata::new(
			false,
			SocketEventStatus::Rejected,
			socket_msg.req_id.sequence,
			Into::<u32>::into(socket_msg.req_id.ChainIndex) as ChainId,
			Into::<u32>::into(socket_msg.ins_code.ChainIndex) as ChainId,
		);

		// transaction executed on External chain's so random delay required.
		// aggregated relay typed transactions are good with low gas coefficient.
		self.request_send_transaction(tx_request, metadata);

		Ok(())
	}

	/// Tries to receive any new rollbackable messages and store's it locally.
	/// The timestamp will be set to the current highest block's timestamp.
	fn receive(&mut self, current_timestamp: u64) {
		while let Ok(msg) = self.rollback_receiver.try_recv() {
			// prevent rollback for bitcoin bridges
			if let Some(bitcoin_chain_id) = self.client.get_bitcoin_chain_id() {
				if Into::<u32>::into(msg.req_id.ChainIndex) as ChainId == bitcoin_chain_id
					|| Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId == bitcoin_chain_id
				{
					continue;
				}
			}

			let sequence = msg.req_id.sequence;
			let key = (sequence, msg.params.tokenIDX0);

			// ignore if the request already exists.
			if self.rollback_msgs.contains_key(&key) {
				continue;
			}
			self.rollback_msgs.insert(key, RollbackableMessage::new(current_timestamp, msg));

			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] 🔃 Received Rollbackable Socket message: {}",
				sub_display_format(SUB_LOG_TARGET),
				sequence,
			);
		}
	}

	/// Request a socket rollback transaction to the target tx request channel.
	fn request_send_transaction(
		&self,
		tx_request: N::TransactionRequest,
		metadata: RollbackMetadata,
	) {
		send_transaction(
			self.client.clone(),
			tx_request,
			SUB_LOG_TARGET.to_string(),
			Arc::new(metadata),
			self.debug_mode,
			self.handle.clone(),
		);
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> SocketRelayBuilder<F, P, N> for SocketRollbackEmitter<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_client(&self) -> Arc<EthClient<F, P, N>> {
		// This will always return the Bifrost client.
		// Used only for `get_sorted_signatures()` on `Outbound::Accepted` rollbacks.
		self.system_clients
			.iter()
			.find(|(_id, client)| client.metadata.is_native)
			.expect(INVALID_BIFROST_NATIVENESS)
			.1
			.clone()
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> PeriodicWorker for SocketRollbackEmitter<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	fn schedule(&self) -> Schedule {
		self.schedule.clone()
	}

	async fn run(&mut self) -> Result<()> {
		loop {
			self.wait_until_next_time().await;

			// executed or rollback handled keys (sequence, tokenIDX0).
			let mut handled_keys: Vec<(RawRequestID, FixedBytes<32>)> = vec![];

			if let Some(latest_block) = self
				.client
				.get_block(self.client.get_block_number().await?.into())
				.hashes()
				.await?
			{
				self.receive(latest_block.header().timestamp());

				// a failing entry (e.g. its chain's RPC is down) is skipped for this pass and kept
				// for the next one, so it cannot block the entries after it
				for (key, rollback_msg) in self.rollback_msgs.clone() {
					let req_id = &rollback_msg.socket_msg.req_id;
					// ignore if the request has already been processed.
					// it should be removed from the local storage.
					match self.is_request_executed(&rollback_msg.socket_msg).await {
						Ok(true) => {
							handled_keys.push(key);
							continue;
						},
						Ok(false) => {},
						Err(error) => {
							br_primitives::log_and_capture!(
								warn,
								&self.client.get_chain_name(),
								SUB_LOG_TARGET,
								"⚠️  Skipping rollback check of request {}-{} this pass: {:?}",
								Into::<u32>::into(req_id.ChainIndex),
								req_id.sequence,
								error
							);
							continue;
						},
					}
					// ignore if the required interval didn't pass.
					if !self.is_request_timeout(
						rollback_msg.timeout_started_at,
						latest_block.header().timestamp(),
					) {
						continue;
					}
					// the pending request has not been processed in the waiting period. rollback should be handled.
					if let Err(error) = self.try_rollback(&rollback_msg.socket_msg).await {
						br_primitives::log_and_capture!(
							error,
							&self.client.get_chain_name(),
							SUB_LOG_TARGET,
							"❗️ Rollback of request {}-{} failed, retrying next pass: {:?}",
							Into::<u32>::into(req_id.ChainIndex),
							req_id.sequence,
							error
						);
						continue;
					}
					// kept until the request is seen executed: the send is fire-and-forget, so a
					// rollback transaction that failed or was dropped is sent again next interval
					let now = latest_block.header().timestamp();
					if let Some(entry) = self.rollback_msgs.get_mut(&key)
						&& !entry.rearm(now)
					{
						br_primitives::log_and_capture!(
							warn,
							&self.client.get_chain_name(),
							SUB_LOG_TARGET,
							"⚠️  Giving up rollback of request {}-{} after {} attempts",
							Into::<u32>::into(req_id.ChainIndex),
							req_id.sequence,
							entry.attempts
						);
						handled_keys.push(key);
					}
				}
			}
			for key in handled_keys {
				self.rollback_msgs.remove(&key);
			}

			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] 🔃 Checked Rollbackable::Socket entries: {}",
				sub_display_format(SUB_LOG_TARGET),
				self.rollback_msgs.len()
			);
		}
	}
}
