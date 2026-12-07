use std::{
	collections::{BTreeMap, HashMap},
	sync::{Arc, Mutex},
};
use tokio::sync::RwLock;

use alloy::{
	network::{Network, TransactionBuilder},
	primitives::{B256, ChainId, U256, b256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
	rpc::types::{Filter, Log},
	sol_types::SolEvent,
};
use array_bytes::Hexify;
use eyre::Result;
use sc_service::SpawnTaskHandle;
use subxt::{OnlineClient, utils::eth::AccountId20};
use tokio::sync::{broadcast::Receiver, mpsc::UnboundedSender};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use br_primitives::{
	bootstrap::{BootstrapSharedData, LogsAtHead},
	constants::{
		cli::DEFAULT_BOOTSTRAP_ROUND_OFFSET, config::BOOTSTRAP_BLOCK_CHUNK_SIZE,
		errors::INVALID_CHAIN_ID, tx::SOCKET_RELAY_RETRY_INTERVAL_MS,
	},
	contracts::socket::{
		Socket_Struct::{Signatures, Socket_Message},
		SocketContract::Socket,
	},
	eth::{BootstrapState, BuiltRelayTransaction, RelayDirection, SocketEventStatus},
	substrate::{CustomConfig, SocketMessagesSubmission, bifrost_runtime},
	tx::{SocketRelayMetadata, XtRequest, XtRequestMessage, XtRequestMetadata, XtRequestSender},
	utils::sub_display_format,
};

use crate::{
	btc::handlers::XtRequester,
	eth::{
		ClientMap, EthClient,
		events::EventMessage,
		handlers::{SocketOnflightMessage, SocketOnflightReceiver},
		send_transaction,
		traits::{
			BootstrapHandler, Handler, HookExecutor, SocketMessageSizeGuard, SocketRelayBuilder,
			hook_msg_info,
		},
	},
	sol::convert::{build_sol_poll_submit, decode_solana_wallet_from_variants},
};

const SUB_LOG_TARGET: &str = "socket-handler";

/// Consecutive on-chain verification attempts that fail to find a pending event
/// before it is dropped as reorged-out. After a reorg the event's transaction
/// goes back to the mempool and is usually re-included within a block or two, so
/// this must comfortably exceed that latency (≈ `MAX_ABSENT_CHECKS` × `call_interval`).
const MAX_ABSENT_CHECKS: u32 = 5;

/// A pending event waiting for block confirmations.
#[derive(Clone, Debug)]
struct PendingEvent {
	/// The log event.
	log: Log,
	/// The block number when this event was received.
	block_number: u64,
	/// Consecutive verification attempts that did not find the event on-chain.
	/// Reset whenever the event is seen again; the event is dropped once this
	/// reaches `MAX_ABSENT_CHECKS`.
	absent_checks: u32,
}

/// A socket relay parked because the destination chain hasn't synced to
/// `req_id.round_id` yet (roundup phase2 still pending for that chain). Retried by
/// `retry_pending_socket_relays` once `authority.latest_round()` catches up.
struct PendingSocketRelay {
	socket_msg: Socket_Message,
	metadata: SocketRelayMetadata,
	is_inbound: bool,
}

/// The essential task that handles `socket relay` related events.
///
/// This handler listens for:
/// 1. TransferPolled messages from TransferPolledHandler → triggers Accepted relay
/// 2. EVM Socket events (Executed, Accepted, etc.) → continues the relay sequence
pub struct SocketRelayHandler<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	/// The `EthClient` to interact with the connected blockchain.
	pub client: Arc<EthClient<F, P, N>>,
	/// The unsigned transaction message sender.
	xt_request_sender: Arc<XtRequestSender>,
	/// The receiver that consumes new events from the block channel.
	event_stream: BroadcastStream<EventMessage>,
	/// The receiver for TransferPolled messages from SocketOnflightHandler.
	/// None when CCCPRelayQueue pallet is absent (legacy mode).
	onflight_receiver: Option<SocketOnflightReceiver>,
	/// The entire clients instantiated in the system. <chain_id, Arc<EthClient>>
	system_clients: Arc<ClientMap<F, P, N>>,
	/// The bifrost client.
	bifrost_client: Arc<EthClient<F, P, N>>,
	/// The rollback sender for each chain.
	rollback_senders: Arc<BTreeMap<ChainId, Arc<UnboundedSender<Socket_Message>>>>,
	/// Outbound submission senders, keyed by Solana cluster `ChainId`. The
	/// handler dispatches to one of these whenever it would otherwise fall
	/// off the end of `system_clients.get(chain_id)` (= the dst chain is a
	/// non-EVM Solana cluster). The vault token accounts the cccp-solana
	/// `poll(...)` IX needs are looked up via the
	/// `crate::sol::pda` helpers using the per-cluster `SolClient` the
	/// upstream wiring keeps in `SolDeps`.
	sol_outbound_senders: Arc<BTreeMap<ChainId, crate::sol::handlers::outbound::SolOutboundSender>>,
	/// The handle to spawn tasks.
	handle: SpawnTaskHandle,
	/// The bootstrap shared data.
	bootstrap_shared_data: Arc<BootstrapSharedData>,
	/// Whether to enable debug mode.
	debug_mode: bool,
	/// Pending events waiting for block confirmations.
	pending_events: Arc<RwLock<Vec<PendingEvent>>>,
	/// Socket relays parked per destination chain because that chain hadn't yet synced to
	/// the relay's `req_id.round_id` (roundup phase2 pending). Uses a plain `Mutex` (no
	/// `Arc`) for interior mutability — the lock is always released before any `.await`,
	/// mirroring `RoundupRelayHandler::pending_relays`.
	pending_socket_relays: Mutex<HashMap<ChainId, Vec<PendingSocketRelay>>>,
	/// The Substrate online client for pallet storage queries.
	sub_client: OnlineClient<CustomConfig>,
}

#[async_trait::async_trait]
impl<F, P, N: Network> Handler for SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	async fn run(&mut self) -> Result<()> {
		let should_bootstrap = self.is_before_bootstrap_state(BootstrapState::NormalStart).await;
		if should_bootstrap {
			self.bootstrap().await?;
		}
		self.wait_for_all_chains_bootstrapped().await?;

		// Interval for checking confirmed events
		let check_interval = tokio::time::Duration::from_millis(self.client.metadata.call_interval);
		let mut check_timer = tokio::time::interval(check_interval);

		// Interval for retrying socket relays parked on a destination-chain round gate.
		let mut socket_retry_interval = tokio::time::interval(tokio::time::Duration::from_millis(
			SOCKET_RELAY_RETRY_INTERVAL_MS,
		));
		// Skip the immediate first tick so we don't retry before any relay has been parked.
		socket_retry_interval.tick().await;

		loop {
			tokio::select! {
				// Handle EVM events - store as pending for confirmation
				evm_msg = self.event_stream.next() => {
					match evm_msg {
						Some(Ok(msg)) => {
								let mut new_pending_count = 0u32;
								let mut immediate_count = 0u32;
								for log in msg.event_logs {
									if self.is_target_contract(&log) && self.is_target_event(log.topic0()) {
										// Check if this event should be processed immediately
										// Inbound + Executed or Outbound + Accepted don't need confirmations
										if self.should_process_immediately(&log) == Some(true) {
											if let Err(e) = self.process_confirmed_log(&log, false).await {
												br_primitives::log_and_capture!(
													error,
													&self.client.get_chain_name(),
													SUB_LOG_TARGET,
													self.client.address().await,
													"❗️ Error processing immediate event: {:?}",
													e
												);
											}
											immediate_count += 1;
										} else {
											self.pending_events.write().await.push(PendingEvent {
												log,
												block_number: msg.block_number,
												absent_checks: 0,
											});
											new_pending_count += 1;
										}
									}
								}
								if immediate_count > 0 {
									log::info!(
										target: &self.client.get_chain_name(),
										"-[{}] ⚡ Processed {} events immediately from #{:?}",
										sub_display_format(SUB_LOG_TARGET),
										immediate_count,
										msg.block_number,
									);
								}
								if new_pending_count > 0 {
									log::info!(
										target: &self.client.get_chain_name(),
										"-[{}] 📦 Queued {} events from #{:?} for confirmation",
										sub_display_format(SUB_LOG_TARGET),
										new_pending_count,
										msg.block_number,
									);
								}
							},
						Some(Err(e)) => {
							log::warn!(
								target: &self.client.get_chain_name(),
								"-[{}] EVM event stream error: {:?}",
								sub_display_format(SUB_LOG_TARGET),
								e,
							);
						},
						None => {
							log::info!(
								target: &self.client.get_chain_name(),
								"-[{}] EVM event stream ended",
								sub_display_format(SUB_LOG_TARGET),
							);
							break;
						},
					}
				},
				// Handle TransferPolled messages from SocketOnflightHandler.
				// Uses std::future::pending() when the receiver is None (legacy mode) so this
				// arm never resolves and the select loop doesn't spin.
				onflight_msg = async {
					match self.onflight_receiver.as_mut() {
						Some(rx) => rx.recv().await,
						None => std::future::pending::<Option<SocketOnflightMessage>>().await,
					}
				} => {
					if let Some(msg) = onflight_msg {
						if let Err(e) = self.process_onflight_message(msg.socket_message).await {
							// the relayer_manager round lookup reverting is logged only, kept out of Sentry
							if format!("{e:?}").contains("round_index out of bounds") {
								log::error!(
									target: &self.client.get_chain_name(),
									"-[{}]-[{}] ❗️ Error processing TransferPolled: asset={}, seq={}, {:?}",
									sub_display_format(SUB_LOG_TARGET),
									self.client.address().await,
									msg.asset_index_hash,
									msg.sequence_id,
									e
								);
							} else {
								br_primitives::log_and_capture!(
									error,
									&self.client.get_chain_name(),
									SUB_LOG_TARGET,
									self.client.address().await,
									"❗️ Error processing TransferPolled: asset={}, seq={}, {:?}",
									msg.asset_index_hash,
									msg.sequence_id,
									e
								);
							}
						}
					}
				},
				// Periodically check for confirmed events
				_ = check_timer.tick() => {
					if let Err(e) = self.process_confirmed_pending_events().await {
						br_primitives::log_and_capture!(
							error,
							&self.client.get_chain_name(),
							SUB_LOG_TARGET,
							self.client.address().await,
							"❗️ Error processing confirmed events: {:?}",
							e
						);
					}
				},
				// Periodically retry socket relays parked on a destination-chain round gate
				_ = socket_retry_interval.tick() => {
					if !self.pending_socket_relays.lock().unwrap().is_empty() {
						if let Err(e) = self.retry_pending_socket_relays().await {
							br_primitives::log_and_capture!(
								error,
								&self.client.get_chain_name(),
								SUB_LOG_TARGET,
								self.client.address().await,
								"❗️ Error retrying pending socket relays: {:?}",
								e
							);
						}
					}
				},
			}
		}

		Ok(())
	}

	async fn process_confirmed_log(&self, log: &Log, is_bootstrap: bool) -> Result<()> {
		match log.log_decode::<Socket>() {
			Ok(decoded_log) => {
				let decoded_socket = decoded_log.inner.data;

				let msg = decoded_socket.msg.clone();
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

				if self.exceeds_max_socket_message_bytes(&msg, SUB_LOG_TARGET).await? {
					return Ok(());
				}

				// In relay-queue mode (CCCP-v2) the Requested status is handled by
				// SocketOnflightHandler via the CCCPRelayQueue pallet. In legacy mode the
				// handler processes it directly, so we only skip when the pallet is present.
				if status == SocketEventStatus::Requested
					&& self.bootstrap_shared_data.cccp_relay_queue_enabled
				{
					log::debug!(
						target: &self.client.get_chain_name(),
						"-[{}] Skipping Requested status (handled by SocketOnflightHandler): seq={}",
						sub_display_format(SUB_LOG_TARGET),
						msg.req_id.sequence,
					);
					return Ok(());
				}

				let is_inbound =
					self.is_inbound_sequence(Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId);

				if self.client.is_asset_migrated_to_n_rail(&msg, log.address(), is_inbound).await? {
					br_primitives::log_and_capture!(
						warn,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						self.client.address().await,
						"⚠️  Ignoring L-Socket event: asset migrated to N-Vault (asset={}, seq={}, tx={:?})",
						msg.params.tokenIDX0,
						msg.req_id.sequence,
						log.transaction_hash,
					);
					return Ok(());
				}
				let metadata = SocketRelayMetadata::new(
					is_inbound,
					status,
					msg.req_id.sequence,
					Into::<u32>::into(msg.req_id.ChainIndex) as ChainId,
					Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId,
					msg.params.to,
					is_bootstrap,
				);

				if !self.is_selected_relayer(&U256::from(msg.req_id.round_id)).await? {
					// do nothing if not selected
					return Ok(());
				}
				if self.bootstrap_shared_data.cccp_relay_queue_enabled {
					// Check if we should execute the hook (Executed status with valid requirements)
					if let Some(variants) = self.should_execute_hook(&msg).await? {
						match self.execute_hook(&msg, variants, &metadata).await {
							Ok(()) => (),
							Err(error) => {
								// we don't propagate the error to prevent hook execution errors fail the entire relay process
								br_primitives::log_and_capture!(
									error,
									&self.client.get_chain_name(),
									SUB_LOG_TARGET,
									self.client.address().await,
									"❗️ Failed to execute hook: {:?} ({})",
									error,
									hook_msg_info(&msg)
								);
							},
						}
					}
					// Check if we should rollback the hook (Rollbacked status with valid requirements)
					if let Some(variants) = self.should_rollback_hook(&msg).await? {
						match self.rollback_hook(&msg, variants, &metadata).await {
							Ok(()) => (),
							Err(error) => {
								// we don't propagate the error to prevent hook rollback errors fail the entire relay process
								br_primitives::log_and_capture!(
									error,
									&self.client.get_chain_name(),
									SUB_LOG_TARGET,
									self.client.address().await,
									"❗️ Failed to rollback hook: {:?} ({})",
									error,
									hook_msg_info(&msg)
								);
							},
						}
					}
				}

				if self.is_sequence_ended(&msg, metadata.status).await? {
					// do nothing if protocol sequence ended
					return Ok(());
				}

				self.submit_brp_outbound_request(msg.clone(), metadata.clone()).await?;

				self.send_socket_message(msg.clone(), metadata.clone(), metadata.is_inbound)
					.await?;
			},
			Err(error) => panic!(
				"[{}]-[{}]-[{}] Unknown error while decoding socket event: {:?}",
				&self.client.get_chain_name(),
				SUB_LOG_TARGET,
				self.client.address().await,
				error,
			),
		}

		Ok(())
	}

	#[inline]
	fn is_target_contract(&self, log: &Log) -> bool {
		let addr = log.address();
		let contracts = &self.client.protocol_contracts;
		addr == *contracts.socket.address()
			|| contracts.legacy_socket.as_ref().is_some_and(|ls| addr == *ls.address())
			|| contracts.bitcoin_socket.as_ref().is_some_and(|bs| addr == *bs.address())
	}

	#[inline]
	fn is_target_event(&self, topic: Option<&B256>) -> bool {
		match topic {
			Some(topic) => topic == &Socket::SIGNATURE_HASH,
			None => false,
		}
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> SocketRelayBuilder<F, P, N> for SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_client(&self) -> Arc<EthClient<F, P, N>> {
		self.client.clone()
	}

	async fn build_transaction(
		&self,
		msg: Socket_Message,
		is_inbound: bool,
		relay_tx_chain_id: ChainId,
	) -> Result<Option<BuiltRelayTransaction<N>>> {
		if let Some(system_client) = self.system_clients.get(&relay_tx_chain_id) {
			let to_socket = system_client.protocol_contracts.socket.address();
			// the original msg must be used for building calldata
			let (signatures, is_external) = if is_inbound {
				self.build_inbound_signatures(msg.clone()).await?
			} else {
				self.build_outbound_signatures(msg.clone()).await?
			};

			return Ok(Some(BuiltRelayTransaction::new(
				self.build_poll_request(msg, signatures).with_to(*to_socket),
				is_external,
			)));
		}
		Ok(None)
	}

	async fn build_inbound_signatures(
		&self,
		mut msg: Socket_Message,
	) -> Result<(Signatures, bool)> {
		let status = SocketEventStatus::try_from(msg.status)?;
		let mut is_external = false;
		let signatures = match status {
			SocketEventStatus::Requested | SocketEventStatus::Failed => Signatures::default(),
			SocketEventStatus::Executed => {
				msg.status = SocketEventStatus::Accepted.into();
				Signatures::from(self.sign_socket_message(msg).await?)
			},
			SocketEventStatus::Reverted => {
				msg.status = SocketEventStatus::Rejected.into();
				Signatures::from(self.sign_socket_message(msg).await?)
			},
			SocketEventStatus::Accepted | SocketEventStatus::Rejected => {
				is_external = true;
				self.get_sorted_signatures(msg).await?
			},
			_ => panic!(
				"[{}]-[{}]-[{}] Unknown socket event status received: {:?}",
				&self.client.get_chain_name(),
				SUB_LOG_TARGET,
				self.client.address().await,
				status
			),
		};
		Ok((signatures, is_external))
	}

	async fn build_outbound_signatures(
		&self,
		mut msg: Socket_Message,
	) -> Result<(Signatures, bool)> {
		let status = SocketEventStatus::try_from(msg.status)?;
		let mut is_external = false;
		let signatures = match status {
			SocketEventStatus::Requested => {
				msg.status = SocketEventStatus::Accepted.into();
				Signatures::from(self.sign_socket_message(msg).await?)
			},
			SocketEventStatus::Accepted | SocketEventStatus::Rejected => {
				is_external = true;
				self.get_sorted_signatures(msg).await?
			},
			SocketEventStatus::Executed | SocketEventStatus::Reverted => Signatures::default(),
			_ => panic!(
				"[{}]-[{}]-[{}] Unknown socket event status received: {:?}",
				&self.client.get_chain_name(),
				SUB_LOG_TARGET,
				self.client.address().await,
				status
			),
		};
		Ok((signatures, is_external))
	}
}

impl<F, P, N: Network> SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	/// Instantiates a new `SocketRelayHandler` instance.
	pub fn new(
		id: ChainId,
		event_receiver: Receiver<EventMessage>,
		onflight_receiver: Option<SocketOnflightReceiver>,
		system_clients: Arc<ClientMap<F, P, N>>,
		bifrost_client: Arc<EthClient<F, P, N>>,
		xt_request_sender: Arc<XtRequestSender>,
		rollback_senders: Arc<BTreeMap<ChainId, Arc<UnboundedSender<Socket_Message>>>>,
		sol_outbound_senders: Arc<
			BTreeMap<ChainId, crate::sol::handlers::outbound::SolOutboundSender>,
		>,
		handle: SpawnTaskHandle,
		bootstrap_shared_data: Arc<BootstrapSharedData>,
		debug_mode: bool,
		sub_client: OnlineClient<CustomConfig>,
	) -> Self {
		let client = system_clients.get(&id).expect(INVALID_CHAIN_ID).clone();

		Self {
			event_stream: BroadcastStream::new(event_receiver),
			client,
			onflight_receiver,
			system_clients,
			bifrost_client,
			xt_request_sender,
			rollback_senders,
			sol_outbound_senders,
			handle,
			bootstrap_shared_data,
			debug_mode,
			pending_events: Arc::new(RwLock::new(Vec::new())),
			pending_socket_relays: Mutex::new(HashMap::new()),
			sub_client,
		}
	}

	/// Process pending events that have received enough block confirmations.
	/// Re-verifies each event on-chain before processing to handle potential reorgs.
	async fn process_confirmed_pending_events(&self) -> Result<()> {
		let latest_block = self.client.get_block_number().await?;
		let block_confirmations = self.client.metadata.block_confirmations;

		// Collect confirmed events with their indices
		let confirmed_indices: Vec<usize> = {
			let pending = self.pending_events.read().await;
			pending
				.iter()
				.enumerate()
				.filter(|(_, e)| latest_block.saturating_sub(e.block_number) >= block_confirmations)
				.map(|(idx, _)| idx)
				.collect()
		};

		if confirmed_indices.is_empty() {
			return Ok(());
		}

		// Track indices to remove and updates to apply
		let mut indices_to_remove: Vec<usize> = Vec::new();
		let mut block_updates: Vec<(usize, u64)> = Vec::new();
		// Events not found on-chain this round (transient after a reorg, or gone).
		let mut absent_bumps: Vec<usize> = Vec::new();

		// Get events to check
		let events_to_check: Vec<(usize, PendingEvent)> = {
			let pending = self.pending_events.read().await;
			confirmed_indices.iter().map(|&idx| (idx, pending[idx].clone())).collect()
		};

		// Process each confirmed event after re-verification
		for (idx, event) in events_to_check {
			match self.verify_event_on_chain(&event).await {
				Ok(Some(current_block)) if current_block == event.block_number => {
					// Block number matches, no reorg, process the event
					log::info!(
						target: &self.client.get_chain_name(),
						"-[{}] ✅ Event confirmed after {} blocks, processing event (block #{}, tx: {})",
						sub_display_format(SUB_LOG_TARGET),
						latest_block.saturating_sub(event.block_number),
						event.block_number,
						event.log.transaction_hash.unwrap_or_default(),
					);

					indices_to_remove.push(idx);

					if let Err(e) = self.process_confirmed_log(&event.log, false).await {
						br_primitives::log_and_capture!(
							error,
							&self.client.get_chain_name(),
							SUB_LOG_TARGET,
							self.client.address().await,
							"❗️ Error processing confirmed event: {:?}",
							e
						);
					}
				},
				Ok(Some(current_block)) => {
					// Block number changed due to reorg, update and wait for confirmations again
					log::info!(
						target: &self.client.get_chain_name(),
						"-[{}] 🔄 Reorg detected for event: block {} -> {}, waiting for confirmations again",
						sub_display_format(SUB_LOG_TARGET),
						event.block_number,
						current_block,
					);
					block_updates.push((idx, current_block));
				},
				Ok(None) => {
					// Not found on-chain. Right after a reorg the emitting transaction
					// sits in the mempool and is re-included a block or two later, so
					// this is often transient. EventManager will not re-deliver an
					// event that is re-mined at the same height, so retry a few times
					// here before giving up.
					let next_absent_checks = event.absent_checks.saturating_add(1);
					if next_absent_checks >= MAX_ABSENT_CHECKS {
						log::warn!(
							target: &self.client.get_chain_name(),
							"-[{}] ⚠️ Event from block #{} not found on-chain after {} checks, dropping (reorged out)",
							sub_display_format(SUB_LOG_TARGET),
							event.block_number,
							next_absent_checks,
						);
						indices_to_remove.push(idx);
					} else {
						log::warn!(
							target: &self.client.get_chain_name(),
							"-[{}] ⚠️ Event from block #{} not found on-chain (check {}/{}), retrying",
							sub_display_format(SUB_LOG_TARGET),
							event.block_number,
							next_absent_checks,
							MAX_ABSENT_CHECKS,
						);
						absent_bumps.push(idx);
					}
				},
				Err(e) => {
					log::warn!(
						target: &self.client.get_chain_name(),
						"-[{}] Failed to verify event on-chain: {:?}, keeping in pending",
						sub_display_format(SUB_LOG_TARGET),
						e,
					);
					// Keep in pending list to retry later
				},
			}
		}

		// Apply block number updates (event re-mined at a new height — seen again,
		// so reset the absent counter)
		if !block_updates.is_empty() {
			let mut pending = self.pending_events.write().await;
			for (idx, new_block) in block_updates {
				if let Some(entry) = pending.get_mut(idx) {
					entry.block_number = new_block;
					entry.absent_checks = 0;
				}
			}
		}

		// Bump the absent counter for events not found on-chain this round
		if !absent_bumps.is_empty() {
			let mut pending = self.pending_events.write().await;
			for idx in absent_bumps {
				if let Some(entry) = pending.get_mut(idx) {
					entry.absent_checks = entry.absent_checks.saturating_add(1);
				}
			}
		}

		// Remove processed/invalidated events
		if !indices_to_remove.is_empty() {
			let mut pending = self.pending_events.write().await;
			// Sort indices in reverse order to maintain correct positions during removal
			indices_to_remove.sort_unstable_by(|a, b| b.cmp(a));
			for idx in indices_to_remove {
				if idx < pending.len() {
					pending.remove(idx);
				}
			}
		}

		Ok(())
	}

	/// Verify that an event still exists on-chain and find its current block.
	/// Returns Ok(Some(block_number)) if the emitting transaction is mined and still
	/// carries the same log (topics and data) from the socket contract, Ok(None) otherwise
	/// (transaction missing, still in the mempool, or re-mined without that log).
	async fn verify_event_on_chain(&self, event: &PendingEvent) -> Result<Option<u64>> {
		let log = &event.log;
		let tx_hash = log.transaction_hash;

		// First check if the transaction still exists and get its current block
		if let Some(tx_hash) = tx_hash {
			use alloy::network::TransactionResponse;

			if let Some(tx) = self.client.get_transaction_by_hash(tx_hash).await? {
				if let Some(current_block) = tx.block_number() {
					// Transaction is mined. Confirm it still emits a log from the
					// socket contract. We deliberately do not match on `log_index`:
					// a reorg that re-mines the transaction into a differently
					// composed block changes the block-level log index even though
					// it is the same event.
					let filter = Filter::new()
						.address(log.address())
						.from_block(current_block)
						.to_block(current_block);

					let logs = self.client.get_logs(&filter).await?;

					// The content must match too: a re-mine can give the transaction a
					// different request ID (its sequence is assigned at execution). The stale
					// copy is then dropped as absent, and EventManager's confirmed-block
					// backstop delivers the canonical log as a new event.
					if logs.iter().any(|l| {
						l.transaction_hash == Some(tx_hash) && l.inner.data == log.inner.data
					}) {
						return Ok(Some(current_block));
					}
				}
			}
		}

		// Transaction/log not found - likely reorged out completely
		Ok(None)
	}

	/// Process onflight message from SocketOnflightHandler.
	/// This triggers the Inbound::Executed / Outbound::Accepted relay after on_flight_poll succeeds.
	async fn process_onflight_message(&self, msg: Socket_Message) -> Result<()> {
		let src_chain_id = Into::<u32>::into(msg.req_id.ChainIndex) as ChainId;
		let dst_chain_id = Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId;
		let is_inbound = self.is_inbound_sequence(dst_chain_id);

		let metadata = SocketRelayMetadata::new(
			is_inbound,
			SocketEventStatus::Requested, // Original status was Requested
			msg.req_id.sequence,
			src_chain_id,
			dst_chain_id,
			msg.params.to,
			false,
		);

		// Check if selected relayer
		if !self.is_selected_relayer(&U256::from(msg.req_id.round_id)).await? {
			log::debug!(
				target: &self.client.get_chain_name(),
				"-[{}] Not selected relayer for round {}, skipping",
				sub_display_format(SUB_LOG_TARGET),
				msg.req_id.round_id,
			);
			return Ok(());
		}

		// Check if sequence already ended
		if self.is_sequence_ended(&msg, metadata.status).await? {
			log::debug!(
				target: &self.client.get_chain_name(),
				"-[{}] Sequence already ended, skipping",
				sub_display_format(SUB_LOG_TARGET),
			);
			return Ok(());
		}

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] 🚀 Processing TransferPolled relay: {}",
			sub_display_format(SUB_LOG_TARGET),
			metadata,
		);

		// Send socket message (build and send transaction)
		self.send_socket_message(msg, metadata, is_inbound).await
	}

	/// Sends the `SocketMessage` to the target chain channel.
	async fn send_socket_message(
		&self,
		socket_msg: Socket_Message,
		metadata: SocketRelayMetadata,
		is_inbound: bool,
	) -> Result<()> {
		let status = SocketEventStatus::try_from(socket_msg.status)?;

		let relay_tx_chain_id = if is_inbound {
			self.get_inbound_relay_tx_chain_id(status, metadata.src_chain_id, metadata.dst_chain_id)
		} else {
			self.get_outbound_relay_tx_chain_id(
				status,
				metadata.src_chain_id,
				metadata.dst_chain_id,
			)
		};

		// Round-readiness gate (EVM targets only): the dst chain's `poll()` signature
		// verification is tied to the authority set registered for `req_id.round_id`. If
		// roundup phase2 (`round_control_relay`) hasn't landed on this dst chain yet
		// (`authority.latest_round() < round_id`), sending now either reverts or verifies
		// against a stale authority set — and starts the rollback timer on a request that
		// would otherwise succeed once phase2 catches up. Park it instead; the periodic
		// `retry_pending_socket_relays` tick resends once the dst chain reports synced.
		if let Some(target_client) = self.system_clients.get(&relay_tx_chain_id) {
			let dst_latest_round =
				target_client.protocol_contracts.authority.latest_round().call().await?;
			if U256::from(socket_msg.req_id.round_id) > dst_latest_round {
				log::info!(
					target: &self.client.get_chain_name(),
					"-[{}] ⏳ dst chain {} not round-synced yet (round {} > latest {}) for {} — parking",
					sub_display_format(SUB_LOG_TARGET),
					relay_tx_chain_id,
					socket_msg.req_id.round_id,
					dst_latest_round,
					metadata,
				);
				let mut pending = self.pending_socket_relays.lock().unwrap();
				let relays = pending.entry(relay_tx_chain_id).or_default();
				if !relays.iter().any(|r| {
					r.socket_msg.req_id.ChainIndex == socket_msg.req_id.ChainIndex
						&& r.socket_msg.req_id.sequence == socket_msg.req_id.sequence
						&& r.metadata.status == metadata.status
				}) {
					relays.push(PendingSocketRelay { socket_msg, metadata, is_inbound });
				}
				return Ok(());
			}
		}

		// Defensive pre-check (EVM targets only): query the destination
		// chain's Socket `poll_filter[req_id][our_addr]` for the bit at
		// position `msg.status`. If it's already set, this relayer has
		// already submitted a poll for that exact (rid, status) — the
		// contract would `revert "poll filtered"`. Skipping here avoids
		// the gas-estimate retry storm we otherwise see on restart when
		// `socket-queue-poller` re-fetches historical events whose
		// pollFilter bits are permanently set on chain (e.g., for
		// transfers that already completed successfully in a prior run).
		if let Some(client) = self.system_clients.get(&relay_tx_chain_id) {
			let our_addr = self.client.address().await;
			match client
				.protocol_contracts
				.socket
				.get_poll_filter(socket_msg.req_id.clone(), our_addr)
				.call()
				.await
			{
				Ok(mask) => {
					let bit_set = (mask >> U256::from(socket_msg.status)) & U256::from(1u64)
						== U256::from(1u64);
					if bit_set {
						// voted already, possibly before a restart: still arm this relayer's
						// rollback timer, which lives only in memory and is otherwise armed only
						// when the vote is sent. Without it, this relayer would never vote to roll
						// back a request whose execution fails. An armed request is not re-armed.
						if self.is_executable(metadata.is_inbound, metadata.status) {
							self.send_rollbackable_request(
								relay_tx_chain_id,
								metadata.clone(),
								socket_msg.clone(),
							)
							.await;
						}
						log::debug!(
							target: &self.client.get_chain_name(),
							"-[{}] skipping {} — pollFilter bit {} already set for relayer {}",
							sub_display_format(SUB_LOG_TARGET),
							metadata,
							socket_msg.status,
							our_addr,
						);
						return Ok(());
					}
				},
				Err(err) => {
					log::debug!(
						target: &self.client.get_chain_name(),
						"-[{}] pollFilter precheck failed for {}: {err:?}, proceeding anyway",
						sub_display_format(SUB_LOG_TARGET),
						metadata,
					);
				},
			}
		}

		// build and send transaction request
		if let Some(built_transaction) = self
			.build_transaction(socket_msg.clone(), is_inbound, relay_tx_chain_id)
			.await?
		{
			self.request_send_transaction(
				relay_tx_chain_id,
				built_transaction.tx_request,
				metadata,
				socket_msg,
			)
			.await;
		} else if self.sol_outbound_senders.contains_key(&relay_tx_chain_id) {
			// `build_transaction` returns `None` whenever `relay_tx_chain_id`
			// is not in `system_clients` (the EVM client map). For Solana
			// destinations this is normal — there is no EVM `poll()` to
			// build, the cccp-solana `poll(...)` IX is constructed downstream
			// by `sol-outbound` from the raw `socket_msg`. Without this
			// fallback the inbound+Accepted (and outbound+Rejected) handoff
			// to Solana silently drops, the Solana side never emits
			// `Committed`/`Rollbacked`, and `cccp-relay-queue`'s
			// `OnFlightTransfers` entry never moves to `FinalizedTransfers`.
			self.dispatch_to_solana(relay_tx_chain_id, metadata, socket_msg).await;
		}

		Ok(())
	}

	/// Retries socket relays parked by the round-readiness gate in `send_socket_message`
	/// because the destination chain hadn't yet synced to the relay's `req_id.round_id`.
	/// Mirrors `RoundupRelayHandler::retry_pending_relays`.
	async fn retry_pending_socket_relays(&self) -> Result<()> {
		let chain_ids: Vec<ChainId> =
			self.pending_socket_relays.lock().unwrap().keys().cloned().collect();

		for dst_chain_id in chain_ids {
			let Some(target_client) = self.system_clients.get(&dst_chain_id) else {
				self.pending_socket_relays.lock().unwrap().remove(&dst_chain_id);
				continue;
			};

			let dst_latest_round =
				target_client.protocol_contracts.authority.latest_round().call().await?;

			// Split off the relays that are now round-synced; leave the rest parked.
			let ready: Vec<PendingSocketRelay> = {
				let mut pending = self.pending_socket_relays.lock().unwrap();
				let Some(relays) = pending.get_mut(&dst_chain_id) else {
					continue;
				};
				let (ready, still_pending): (Vec<_>, Vec<_>) = std::mem::take(relays)
					.into_iter()
					.partition(|r| U256::from(r.socket_msg.req_id.round_id) <= dst_latest_round);
				*relays = still_pending;
				if relays.is_empty() {
					pending.remove(&dst_chain_id);
				}
				ready
			};

			for relay in ready {
				log::info!(
					target: &self.client.get_chain_name(),
					"-[{}] 🔄 Retrying parked socket relay to chain {} now that round {} is synced",
					sub_display_format(SUB_LOG_TARGET),
					dst_chain_id,
					relay.socket_msg.req_id.round_id,
				);
				// Isolate per-relay failures: a transient RPC error on one relay must not
				// drop the remaining `ready` relays, which were already spliced out of
				// `pending_socket_relays` above. Re-park on failure instead of propagating.
				if let Err(e) = self
					.send_socket_message(
						relay.socket_msg.clone(),
						relay.metadata.clone(),
						relay.is_inbound,
					)
					.await
				{
					br_primitives::log_and_capture!(
						error,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						self.client.address().await,
						"❗️ Failed to retry parked socket relay to chain {}, re-parking: {:?}",
						dst_chain_id,
						e
					);
					self.pending_socket_relays
						.lock()
						.unwrap()
						.entry(dst_chain_id)
						.or_default()
						.push(relay);
				}
			}
		}

		Ok(())
	}

	/// Get the chain ID of the inbound sequence relay transaction.
	fn get_inbound_relay_tx_chain_id(
		&self,
		status: SocketEventStatus,
		src_chain_id: ChainId,
		dst_chain_id: ChainId,
	) -> ChainId {
		match status {
			SocketEventStatus::Requested
			| SocketEventStatus::Failed
			| SocketEventStatus::Executed
			| SocketEventStatus::Reverted => dst_chain_id,
			SocketEventStatus::Accepted | SocketEventStatus::Rejected => src_chain_id,
			_ => panic!(
				"[{}]-[{}] Unknown socket event status received: {:?}",
				&self.client.get_chain_name(),
				SUB_LOG_TARGET,
				status
			),
		}
	}

	/// Get the chain ID of the outbound sequence relay transaction.
	fn get_outbound_relay_tx_chain_id(
		&self,
		status: SocketEventStatus,
		src_chain_id: ChainId,
		dst_chain_id: ChainId,
	) -> ChainId {
		match status {
			SocketEventStatus::Requested
			| SocketEventStatus::Executed
			| SocketEventStatus::Reverted => src_chain_id,
			SocketEventStatus::Accepted | SocketEventStatus::Rejected => dst_chain_id,
			_ => panic!(
				"[{}]-[{}] Unknown socket event status received: {:?}",
				&self.client.get_chain_name(),
				SUB_LOG_TARGET,
				status
			),
		}
	}

	/// Compare the request status recorded in source chain with event status to determine if the
	/// event has already been committed or rollbacked.
	///
	/// The source chain's owning contract (L-Socket or N-Socket) is resolved via the asset's
	/// migration state (`tokenIDX0`), which is correct regardless of which chain's event is
	/// currently being processed — unlike relying on the observed log's address.
	async fn is_sequence_ended(
		&self,
		socket_msg: &Socket_Message,
		status: SocketEventStatus,
	) -> Result<bool> {
		let src = Into::<u32>::into(socket_msg.req_id.ChainIndex) as ChainId;
		let dst = Into::<u32>::into(socket_msg.ins_code.ChainIndex) as ChainId;

		// if inbound::accepted and relaying to bitcoin we consider as ended
		if let Some(bitcoin_chain_id) = self.client.get_bitcoin_chain_id() {
			if self.is_inbound_sequence(dst) && bitcoin_chain_id == src {
				return Ok(matches!(status, SocketEventStatus::Accepted));
			}
		}

		if let Some(src_client) = &self.system_clients.get(&src) {
			let src_socket_address =
				src_client.resolve_socket_address(socket_msg.params.tokenIDX0, true).await?;

			let request = if let Some(legacy_socket) = &src_client.protocol_contracts.legacy_socket
			{
				if src_socket_address == *legacy_socket.address() {
					legacy_socket.get_request(socket_msg.req_id.clone()).call().await?
				} else {
					src_client
						.protocol_contracts
						.socket
						.get_request(socket_msg.req_id.clone())
						.call()
						.await?
				}
			} else {
				src_client
					.protocol_contracts
					.socket
					.get_request(socket_msg.req_id.clone())
					.call()
					.await?
			};
			return Ok(matches!(
				SocketEventStatus::try_from(&request.field[0])?,
				SocketEventStatus::Committed | SocketEventStatus::Rollbacked
			));
		}
		Ok(false)
	}

	/// Verifies whether the socket event is an inbound sequence.
	fn is_inbound_sequence(&self, dst_chain_id: ChainId) -> bool {
		matches!(
			(self.client.chain_id() == dst_chain_id, self.client.metadata.if_destination_chain),
			(true, RelayDirection::Inbound) | (false, RelayDirection::Outbound)
		)
	}

	/// Determines if an event should be processed immediately without waiting for confirmations.
	/// Returns true for:
	/// - Inbound + Executed: The transaction was executed on dst chain, no need to wait
	/// - Outbound + Accepted: The transaction was accepted on src chain, no need to wait
	fn should_process_immediately(&self, log: &Log) -> Option<bool> {
		match log.log_decode::<Socket>() {
			Ok(decoded_log) => {
				let msg = &decoded_log.inner.data.msg;
				// an unknown status goes to the pending queue, where process_confirmed_log skips it
				let status = SocketEventStatus::try_from(msg.status).ok()?;
				let dst_chain_id = Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId;
				let is_inbound = self.is_inbound_sequence(dst_chain_id);

				let should_skip_confirmation = matches!(
					(is_inbound, status),
					(true, SocketEventStatus::Executed) | (false, SocketEventStatus::Accepted)
				);

				Some(should_skip_confirmation)
			},
			Err(_) => None,
		}
	}

	/// Verifies whether the socket event is on an executable(=rollbackable) state.
	fn is_executable(&self, is_inbound: bool, status: SocketEventStatus) -> bool {
		matches!(
			(is_inbound, status),
			(true, SocketEventStatus::Requested) | (false, SocketEventStatus::Accepted)
		)
	}

	/// Verifies whether the current relayer was selected at the given round.
	async fn is_selected_relayer(&self, round: &U256) -> Result<bool> {
		let relayer_manager =
			self.bifrost_client.protocol_contracts.relayer_manager.as_ref().unwrap();
		let res = relayer_manager
			.is_previous_selected_relayer(*round, self.client.address().await, false)
			.call()
			.await?;
		Ok(res)
	}

	/// Request send socket relay transaction to the target event channel.
	async fn request_send_transaction(
		&self,
		chain_id: ChainId,
		tx_request: N::TransactionRequest,
		metadata: SocketRelayMetadata,
		socket_msg: Socket_Message,
	) {
		if let Some(client) = self.system_clients.get(&chain_id) {
			if self.is_executable(metadata.is_inbound, metadata.status) {
				self.send_rollbackable_request(chain_id, metadata.clone(), socket_msg).await;
			}

			let metadata = Arc::new(metadata);
			send_transaction(
				client.clone(),
				tx_request,
				format!("{} ({})", SUB_LOG_TARGET, self.client.get_chain_name()),
				metadata,
				self.debug_mode,
				self.handle.clone(),
			);
			return;
		}

		// No EVM client for this `chain_id` — fall back to the Solana
		// outbound dispatcher. The `tx_request` argument is unused on the
		// Solana path because the cccp-solana `poll(...)` IX is built from
		// the raw `socket_msg` (we ABI-decode it again on the Solana
		// program), but it stays in the signature for symmetry with the
		// EVM path.
		let _ = tx_request;
		self.dispatch_to_solana(chain_id, metadata, socket_msg).await;
	}

	/// Forward an outbound `Socket_Message` to the per-cluster Solana
	/// outbound queue. Mirrors the EVM `send_transaction` path but uses
	/// the cccp-solana `poll(...)` instruction builder instead of an
	/// alloy contract call.
	async fn dispatch_to_solana(
		&self,
		chain_id: ChainId,
		metadata: SocketRelayMetadata,
		socket_msg: Socket_Message,
	) {
		let Some(sender) = self.sol_outbound_senders.get(&chain_id) else {
			log::debug!(
				target: &self.client.get_chain_name(),
				"-[{}] no EVM or Solana sender for dst chain {chain_id}; skipping {}",
				sub_display_format(SUB_LOG_TARGET),
				metadata,
			);
			return;
		};

		// Convert the EVM `Socket_Message` into the borsh-mirror used by
		// the Solana ix builder. The cross-impl tests in
		// `crate::sol::codec::tests::cross_impl_request_id_pack` and
		// friends pin the byte format so this conversion can never drift.
		let mut sol_submit = match build_sol_poll_submit(&socket_msg) {
			Ok(s) => s,
			Err(err) => {
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Failed to convert socket message into Solana PollSubmit: {err}"
				);
				return;
			},
		};

		// Populate the relayer signatures for the cccp-solana `poll(...)`
		// IX. `build_sol_poll_submit` deliberately leaves `sigs` empty so
		// the caller can attach the right set — for the dispatch-to-Solana
		// leg we want the BFC-side aggregated signatures already collected
		// in `polled_sigs[req_id][status]`. cccp-solana verifies the same
		// secp256k1 signatures over the same encoded message, so the
		// EVM-stored set is reusable verbatim (re-wrapped from alloy
		// fixed-byte to plain `[u8; 32]` by `evm_to_sol_signatures`).
		// Without this step the IX downstream would carry zero sigs,
		// `sol-outbound`'s `submit_signatures` loop would emit nothing,
		// and the on-chain majority check would reject the poll.
		match self.get_sorted_signatures(socket_msg.clone()).await {
			Ok(evm_sigs) => {
				sol_submit.sigs = crate::sol::convert::evm_to_sol_signatures(&evm_sigs);
			},
			Err(err) => {
				log::warn!(
					target: &self.client.get_chain_name(),
					"-[{}] (sol-route) {} skipped — failed to fetch BFC sigs: {err}",
					sub_display_format(SUB_LOG_TARGET),
					metadata,
				);
				return;
			},
		}

		// `asset_index` for the cccp-solana `poll(...)` IX seeds the
		// `asset_config` PDA. We re-use `params.tokenIDX0` directly —
		// EVM-side `Vault.assets_config` and on-chain `AssetConfig` PDA
		// are keyed by the same 32-byte index.
		let asset_index = crate::sol::codec::AssetIndex(socket_msg.params.tokenIDX0.into());

		// Solana wallet of the recipient. The CCCP Task_Params.to slot is
		// only 20 bytes (= EVM address) so we can't fit a 32-byte
		// solana_sdk::Pubkey there. The convention used by the cccp-solana
		// `request` IX is to embed the depositor's Solana wallet in
		// `Task_Params.variants[0..32]` so the BFC side can echo it back
		// in any subsequent outbound message destined for that user.
		let recipient_wallet = match decode_solana_wallet_from_variants(&socket_msg.params.variants)
		{
			Ok(pk) => pk,
			Err(err) => {
				log::warn!(
					target: &self.client.get_chain_name(),
					"-[{}] (sol-route) {} skipped — variants did not carry a Solana wallet: {err}",
					sub_display_format(SUB_LOG_TARGET),
					metadata,
				);
				return;
			},
		};

		let job = crate::sol::handlers::outbound::SolOutboundJob::PollFromBfc {
			submit: sol_submit,
			asset_index,
			recipient_wallet,
		};

		match sender.send(job) {
			Ok(()) => log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] 📤 (sol-route) enqueued {} for cluster {chain_id}",
				sub_display_format(SUB_LOG_TARGET),
				metadata,
			),
			Err(err) => {
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Failed to enqueue {} on Solana cluster {chain_id}: {err}",
					metadata
				);
			},
		}
	}

	/// Sends a rollbackable socket message to the rollback channel.
	/// The received message will be handled when the interval has been reached.
	async fn send_rollbackable_request(
		&self,
		chain_id: ChainId,
		metadata: SocketRelayMetadata,
		socket_msg: Socket_Message,
	) {
		if let Some(rollback_sender) = self.rollback_senders.get(&chain_id) {
			match rollback_sender.send(socket_msg) {
				Ok(()) => log::info!(
					target: &self.client.get_chain_name(),
					"-[{}] 🔃 Store rollbackable socket message: {}",
					sub_display_format(SUB_LOG_TARGET),
					metadata
				),
				Err(error) => {
					br_primitives::log_and_capture!(
						error,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						self.client.address().await,
						"❗️ Failed to store rollbackable socket message: {}, Error: {}",
						metadata,
						error
					);
				},
			}
		}
	}

	async fn submit_brp_outbound_request(
		&self,
		msg: Socket_Message,
		metadata: SocketRelayMetadata,
	) -> Result<()> {
		let dst = Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId;
		let status = SocketEventStatus::try_from(msg.status)?;

		if let Some(bitcoin_chain_id) = self.client.get_bitcoin_chain_id() {
			// it should be a BRP outbound request (bifrost to bitcoin)
			if self.is_inbound_sequence(dst) || dst != bitcoin_chain_id {
				return Ok(());
			}
			if self.client.chain_id() == 3068 {
				if msg.params.tokenIDX0
					!= b256!("0x000000030000000300000bfccb4e4f67b33eebfc17c82cf6e8c0b56d269aeb79")
				{
					return Ok(());
				}
			}
			if self.client.chain_id() == 49088 {
				if msg.params.tokenIDX0
					!= b256!("0x00000003000000030000bfc0847018622152e78b1cd7a55d65024a1a079d90da")
				{
					return Ok(());
				}
			}
			// we only submit the request if the status is accepted
			if status != SocketEventStatus::Accepted {
				return Ok(());
			}
			let encoded_msg: Vec<u8> = msg.into();
			let signature =
				self.client.sign_message(encoded_msg.hexify_prefixed().as_bytes()).await?.into();
			let call = XtRequest::SubmitOutboundRequests(
				bifrost_runtime::tx().blaze().submit_outbound_requests(
					SocketMessagesSubmission {
						authority_id: AccountId20(self.client.address().await.0.0),
						messages: vec![encoded_msg],
					},
					signature,
				),
			);
			match self.xt_request_sender.send(XtRequestMessage::new(
				call,
				XtRequestMetadata::SubmitOutboundRequests(metadata.clone()),
			)) {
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
		}
		Ok(())
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> BootstrapHandler for SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_chain_id(&self) -> ChainId {
		self.client.metadata.id
	}

	fn bootstrap_shared_data(&self) -> Arc<BootstrapSharedData> {
		self.bootstrap_shared_data.clone()
	}

	async fn bootstrap(&self) -> Result<()> {
		self.wait_for_bootstrap_state(BootstrapState::BootstrapSocketRelay).await?;

		// The replay window ends at `fetched_at`, the chain head when the logs were fetched
		// (possibly by SocketQueuePoller, a while ago). Logs not yet `block_confirmations` deep
		// then wait in the live confirmation queue (and get its on-chain re-check), exactly as if
		// they had been seen live; deeper ones are processed now. Measuring against the head of
		// now would skip the re-check for a shallow log that a reorg removed since.
		let (fetched_at, logs) = self.bootstrap_events_with_head().await?;
		let block_confirmations = self.client.metadata.block_confirmations;
		for log in logs {
			let block_number = log.block_number.unwrap_or(fetched_at);
			if fetched_at.saturating_sub(block_number) < block_confirmations
				&& self.should_process_immediately(&log) != Some(true)
			{
				let mut pending = self.pending_events.write().await;
				// a restart after a partly failed bootstrap replays logs it already queued
				let queued = pending.iter().any(|event| {
					event.log.transaction_hash == log.transaction_hash
						&& event.log.inner == log.inner
				});
				if !queued {
					pending.push(PendingEvent { log, block_number, absent_checks: 0 });
				}
				continue;
			}
			// one failing log must not stop the replay: it is retried, then skipped and logged,
			// as the live path does. Aborting would restart bootstrap on the same log until it
			// left the window (e.g. a round outside the relay-manager cache reverts every
			// time), with every other chain's handlers waiting for this chain meanwhile.
			if let Err(error) =
				crate::retry_default(|| self.process_confirmed_log(&log, true)).await
			{
				br_primitives::log_and_capture!(
					error,
					&self.client.get_chain_name(),
					SUB_LOG_TARGET,
					self.client.address().await,
					"❗️ Skipping bootstrap Socket log (tx: {:?}) after retries: {:?}",
					log.transaction_hash,
					error
				);
			}
		}

		self.set_bootstrap_state(BootstrapState::NormalStart).await;
		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] ⚙️  [Bootstrap mode] BootstrapSocketRelay → NormalStart",
			sub_display_format(SUB_LOG_TARGET),
		);
		Ok(())
	}

	async fn get_bootstrap_events(&self) -> Result<Vec<Log>> {
		Ok(self.bootstrap_events_with_head().await?.1)
	}
}

impl<F, P, N: Network> SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// The bootstrap Socket logs and the chain head they were fetched at.
	async fn bootstrap_events_with_head(&self) -> Result<LogsAtHead> {
		let chain_id = self.client.chain_id();

		// Reuse logs cached by SocketQueuePoller (which runs first in
		// BootstrapSocketRelayQueue) to avoid a duplicate eth_getLogs call.
		if let Some(cached) = self.bootstrap_shared_data.take_bootstrap_socket_logs(chain_id).await
		{
			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] ⚙️  [Bootstrap mode] Reusing {} cached Socket events (no duplicate eth_getLogs)",
				sub_display_format(SUB_LOG_TARGET),
				cached.1.len(),
			);
			return Ok(cached);
		}

		// Fallback: fetch directly when no cache is available (e.g. bootstrap
		// ran without SocketQueuePoller, or cache was already consumed).
		let (mut fetched_at, mut logs) = (0, vec![]);

		if let Some(bootstrap_config) = &self.bootstrap_shared_data.bootstrap_config {
			let round_info = if self.client.metadata.is_native {
				self.client.protocol_contracts.authority.round_info().call().await?
			} else {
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
			fetched_at = to_block;

			log::warn!(
				target: &self.client.get_chain_name(),
				"-[{}] ⚙️  [Bootstrap mode] Cache miss – fetching Socket events from block {} to {}",
				sub_display_format(SUB_LOG_TARGET),
				from_block,
				to_block,
			);

			// Split from_block into smaller chunks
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
		}

		Ok((fetched_at, logs))
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> XtRequester<F, P, N> for SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn xt_request_sender(&self) -> Arc<XtRequestSender> {
		self.xt_request_sender.clone()
	}

	fn bfc_client(&self) -> Arc<EthClient<F, P, N>> {
		self.client.clone()
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> HookExecutor<F, P, N> for SocketRelayHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	fn debug_mode(&self) -> bool {
		self.debug_mode
	}

	fn handle(&self) -> SpawnTaskHandle {
		self.handle.clone()
	}

	fn get_client(&self) -> Arc<EthClient<F, P, N>> {
		self.client.clone()
	}

	fn get_bifrost_client(&self) -> Arc<EthClient<F, P, N>> {
		self.bifrost_client.clone()
	}

	fn get_system_client(&self, chain_id: &ChainId) -> Option<Arc<EthClient<F, P, N>>> {
		self.system_clients.get(chain_id).cloned()
	}

	fn get_sub_client(&self) -> OnlineClient<CustomConfig> {
		self.sub_client.clone()
	}
}

impl<F, P, N: Network> SocketMessageSizeGuard for SocketRelayHandler<F, P, N>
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

#[cfg(test)]
mod tests {
	use alloy::{
		dyn_abi::SolType,
		primitives::{address, bytes},
		providers::ProviderBuilder,
		sol_types::SolEvent,
	};
	use array_bytes::Hexify;
	use br_primitives::contracts::socket::{
		Socket_Struct::RequestID,
		SocketContract::{self, Socket},
		Variants,
	};
	use std::sync::Arc;

	#[tokio::test]
	async fn test_is_already_done() {
		let src_provider = Arc::new(ProviderBuilder::new().connect_http("".parse().unwrap()));
		let dst_provider = Arc::new(ProviderBuilder::new().connect_http("".parse().unwrap()));

		let src_socket = SocketContract::new(
			address!("d551F33Ca8eCb0Be83d8799D9C68a368BA36Dd52"),
			src_provider.clone(),
		);
		let dst_socket = SocketContract::new(
			address!("b5Fa48E8B9b89760a9f9176388D1B64A8D4968dF"),
			dst_provider.clone(),
		);

		let request_id =
			RequestID { ChainIndex: [0, 0, 11, 252].into(), round_id: 677, sequence: 3446 };
		println!("request_id : {:?}", request_id);

		let src_request = src_socket.get_request(request_id.clone()).call().await.unwrap();
		println!("src_request : {:?}", src_request);
		let dst_request = dst_socket.get_request(request_id).call().await.unwrap();
		println!("dst_request : {:?}", dst_request);
	}

	#[test]
	fn test_socket_event_decode() {
		let data = bytes!(
			"00000000000000000000000000000000000000000000000000000000000000200000bfc000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000266100000000000000000000000000000000000000000000000000000000000009f2000000000000000000000000000000000000000000000000000000000000000100014a3400000000000000000000000000000000000000000000000000000000030203010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000e000000004000000030000bfc0adcbd5ec26a0bfb347d14f449adca193005f97be000000000000000000000000000000000000000000000000000000000000000000000000000000000000000055b57a7a0f41d668c584b2246d373b639084eaed00000000000000000000000055b57a7a0f41d668c584b2246d373b639084eaed0000000000000000000000000000000000000000000000000007c1c5cf6a93af00000000000000000000000000000000000000000000000000000000000000c00000000000000000000000000000000000000000000000000000000000000000"
		);

		match Socket::abi_decode_data(&data) {
			Ok(socket) => {
				let size_mb = data.len() as f64 / (1024.0 * 1024.0);
				println!(
					"socket message (raw) byte size -> {} bytes ({:.6} MB)",
					data.len(),
					size_mb
				);

				let socket_msg = socket.0;
				let req_id = socket_msg.req_id;
				let status = socket_msg.status;
				let ins_code = socket_msg.ins_code;
				let params = socket_msg.params;

				println!("req_id.chain -> {:?}", req_id.ChainIndex);
				println!("req_id.round_id -> {:?}", req_id.round_id);
				println!("req_id.sequence -> {:?}", req_id.sequence);

				println!("status -> {:?}", status);

				println!("ins_code.chain -> {:?}", ins_code.ChainIndex);
				println!("ins_code.method -> {:?}", ins_code.RBCmethod);

				println!("params.tokenIDX0 -> {:?}", params.tokenIDX0);
				println!("params.tokenIDX1 -> {:?}", params.tokenIDX1);
				println!("params.refund -> {:?}", params.refund);
				println!("params.to -> {:?}", params.to);
				println!("params.amount -> {:?}", params.amount);
				println!("params.variants -> {:?}", params.variants);

				// Decode the variants field only when non-empty; empty payload causes Overrun.
				let variants = if params.variants.is_empty() {
					None
				} else {
					// The data contains encoded struct content without the outer tuple wrapper.
					// Prepend an offset pointer (0x20) so ABI decoding finds the struct at byte 32.
					let mut wrapped_data = Vec::with_capacity(32 + params.variants.len());
					wrapped_data.extend_from_slice(&[0u8; 31]); // 31 zero bytes
					wrapped_data.push(0x20); // offset = 32 bytes
					wrapped_data.extend_from_slice(&params.variants);
					Some(<Variants as SolType>::abi_decode(&wrapped_data))
				};
				println!("variants -> {:?}", variants);

				if let Some(Ok(v)) = &variants {
					println!("  sender: {:?}", v.sender);
					println!("  receiver: {:?}", v.receiver);
					println!("  refund: {:?}", v.refund);
					println!("  max_tx_fee: {:?}", v.max_tx_fee);
					println!(
						"  message: {:?} ({})",
						v.message,
						String::from_utf8_lossy(&v.message)
					);
				}
			},
			Err(error) => {
				panic!("decode failed -> {}", error);
			},
		}
	}

	#[test]
	fn test_socket_msg_decode() {
		let req_id_chain = [0, 0, 39, 18].hexify_prefixed();
		let ins_code_chain = [0, 0, 191, 192].hexify_prefixed();
		let ins_code_method = [3, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].hexify_prefixed();

		let params_tokenidx0 = [
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0,
		]
		.hexify_prefixed();
		let params_tokenidx1 = [
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0,
		]
		.hexify_prefixed();

		println!("req_id_chain -> {:?}", req_id_chain);
		println!("ins_code_chain -> {:?}", ins_code_chain);
		println!("ins_code_method -> {:?}", ins_code_method);
		println!("params_tokenidx0 -> {:?}", params_tokenidx0);
		println!("params_tokenidx1 -> {:?}", params_tokenidx1);
	}
}
