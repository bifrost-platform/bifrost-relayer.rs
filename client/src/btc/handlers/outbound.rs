use crate::{
	btc::handlers::{Handler, LOG_TARGET},
	eth::{EthClient, send_transaction, traits::SocketRelayBuilder},
};

use alloy::{
	network::Network,
	primitives::{ChainId, keccak256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
	sol_types::SolEvent,
};
use br_primitives::{
	bootstrap::BootstrapSharedData,
	btc::{Event, EventMessage as BTCEventMessage, EventType},
	contracts::{
		blaze::BlazeInstance,
		socket::{Socket_Struct::Socket_Message, SocketContract::Socket},
		socket_queue::SocketQueueInstance,
	},
	eth::{BuiltRelayTransaction, SocketEventStatus},
	substrate::{BroadcastSubmission, EthereumSignature, bifrost_runtime},
	tx::{
		BroadcastPollMetadata, SocketRelayMetadata, XtRequest, XtRequestMessage, XtRequestMetadata,
		XtRequestSender,
	},
	utils::sub_display_format,
};
use eyre::Result;
use miniscript::bitcoin::{Txid, hashes::Hash};
use sc_service::SpawnTaskHandle;
use std::{collections::HashSet, sync::Arc};
use subxt::utils::eth::AccountId20;
use tokio::sync::broadcast::Receiver;
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use super::{BootstrapHandler, EventMessage, XtRequester};

const SUB_LOG_TARGET: &str = "outbound-handler";

pub struct OutboundHandler<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// `EthClient` to interact with Bifrost network.
	pub bfc_client: Arc<EthClient<F, P, N>>,
	/// The unsigned transaction message sender.
	xt_request_sender: Arc<XtRequestSender>,
	/// The receiver that consumes new events from the block channel.
	event_stream: BroadcastStream<BTCEventMessage>,
	/// Event type which this handler should handle.
	target_event: EventType,
	/// The bootstrap shared data.
	bootstrap_shared_data: Arc<BootstrapSharedData>,
	/// The handle to spawn tasks.
	handle: SpawnTaskHandle,
	/// Whether to enable debug mode.
	debug_mode: bool,
}

impl<F, P, N: Network> OutboundHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	pub fn new(
		bfc_client: Arc<EthClient<F, P, N>>,
		xt_request_sender: Arc<XtRequestSender>,
		event_receiver: Receiver<BTCEventMessage>,
		bootstrap_shared_data: Arc<BootstrapSharedData>,
		handle: SpawnTaskHandle,
		debug_mode: bool,
	) -> Self {
		Self {
			bfc_client,
			xt_request_sender,
			event_stream: BroadcastStream::new(event_receiver),
			target_event: EventType::Outbound,
			bootstrap_shared_data,
			handle,
			debug_mode,
		}
	}

	#[inline]
	fn socket_queue(&self) -> &SocketQueueInstance<F, P, N> {
		self.bfc_client.protocol_contracts.socket_queue.as_ref().unwrap()
	}

	#[inline]
	fn blaze(&self) -> &BlazeInstance<F, P, N> {
		self.bfc_client.protocol_contracts.blaze.as_ref().unwrap()
	}

	/// Check if the transaction was originated by CCCP. If true, returns the composed socket messages.
	async fn check_socket_queue(&self, txid: Txid) -> Result<Vec<Socket_Message>> {
		let socket_messages =
			self.socket_queue().outbound_tx(txid.to_byte_array().into()).call().await?;

		socket_messages
			.iter()
			.map(|bytes| Socket::abi_decode_data(bytes).map(|decoded| decoded.0))
			.collect::<Result<Vec<_>, _>>()
			.map_err(|e| e.into())
	}

	async fn broadcast_poll(&self, txid: Txid) -> Result<()> {
		if self
			.blaze()
			.is_tx_broadcastable(txid.to_byte_array().into(), self.bfc_client.address().await)
			.call()
			.await?
		{
			let (call, metadata) = self.build_unsigned_tx(txid).await?;
			self.request_send_transaction(call, metadata).await;
		}
		Ok(())
	}

	async fn build_payload(
		&self,
		txid: Txid,
	) -> Result<(BroadcastSubmission<AccountId20>, EthereumSignature)> {
		let msg = BroadcastSubmission {
			authority_id: AccountId20(self.bfc_client.address().await.0.0),
			txid: txid.to_byte_array().into(),
		};
		let signature = self
			.bfc_client
			.sign_message(&[keccak256("BroadcastPoll").as_slice(), txid.as_ref()].concat())
			.await?
			.into();

		Ok((msg, signature))
	}

	async fn build_unsigned_tx(&self, txid: Txid) -> Result<(XtRequest, BroadcastPollMetadata)> {
		let (msg, signature) = self.build_payload(txid).await?;
		let metadata = BroadcastPollMetadata::new(txid);
		Ok((
			XtRequest::BroadcastPoll(bifrost_runtime::tx().blaze().broadcast_poll(msg, signature)),
			metadata,
		))
	}

	/// Send the transaction request message to the channel.
	async fn request_send_transaction(&self, call: XtRequest, metadata: BroadcastPollMetadata) {
		match self
			.xt_request_sender
			.send(XtRequestMessage::new(call, XtRequestMetadata::BroadcastPoll(metadata.clone())))
		{
			Ok(_) => log::info!(
				target: &self.bfc_client.get_chain_name(),
				"-[{}] 🔖 Request unsigned transaction: {}",
				sub_display_format(SUB_LOG_TARGET),
				metadata
			),
			Err(error) => {
				br_primitives::log_and_capture!(
					error,
					&self.bfc_client.get_chain_name(),
					SUB_LOG_TARGET,
					self.bfc_client.address().await,
					"❗️ Failed to send unsigned transaction: {}, Error: {}",
					metadata,
					error
				);
			},
		}
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> Handler for OutboundHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N> + 'static,
	P: Provider<N> + 'static,
{
	async fn run(&mut self) -> Result<()> {
		self.wait_for_all_chains_bootstrapped().await?;
		while let Some(item) = self.event_stream.next().await {
			let msg = match item {
				Ok(msg) => msg,
				// overwritten messages cannot be replayed: report the loss and go on
				Err(lagged) => {
					br_primitives::log_and_capture!(
						warn,
						&self.bfc_client.get_chain_name(),
						SUB_LOG_TARGET,
						self.bfc_client.address().await,
						"⚠️  Bitcoin event stream {:?}, those outbound transactions are not handled",
						lagged
					);
					continue;
				},
			};
			if !self.is_target_event(msg.event_type) {
				continue;
			}
			// one failing call is retried, then skips only what it concerns: an error used to end
			// run() and drop the rest of the block's events, which are never sent again
			match crate::retry_default(|| self.bfc_client.is_selected_relayer()).await {
				Ok(true) => {},
				Ok(false) => continue,
				Err(error) => {
					br_primitives::log_and_capture!(
						error,
						&self.bfc_client.get_chain_name(),
						SUB_LOG_TARGET,
						self.bfc_client.address().await,
						"❗️ Skipping Bitcoin block #{} outbound events, selection check failed: {:?}",
						msg.block_number,
						error
					);
					continue;
				},
			}

			log::info!(
				target: LOG_TARGET,
				"-[{}] 📦 Imported #{:?} with target logs({:?})",
				sub_display_format(SUB_LOG_TARGET),
				msg.block_number,
				msg.events.len()
			);

			let mut seen_txids = HashSet::new();
			for event in msg.events {
				if !seen_txids.insert(event.txid) {
					continue;
				}
				// not retried as a whole: process_event retries each read itself, so a relay it has
				// already sent is never sent again
				if let Err(error) = self.process_event(&event).await {
					br_primitives::log_and_capture!(
						error,
						&self.bfc_client.get_chain_name(),
						SUB_LOG_TARGET,
						self.bfc_client.address().await,
						"❗️ Skipping Bitcoin outbound transaction {} after retries: {:?}",
						event.txid,
						error
					);
				}
			}
		}

		Ok(())
	}

	async fn process_event(&self, event: &Event) -> Result<()> {
		let txid = {
			let mut slice: [u8; 32] = event.txid.to_byte_array();
			slice.reverse();
			Txid::from_slice(&slice)?
		};

		let socket_queue = crate::retry_default(|| self.check_socket_queue(txid)).await?;
		for mut msg in socket_queue {
			msg.status = SocketEventStatus::Executed.into();

			if let Some(built_transaction) = crate::retry_default(|| {
				self.build_transaction(msg.clone(), false, Default::default())
			})
			.await?
			{
				send_transaction(
					self.bfc_client.clone(),
					built_transaction.tx_request,
					format!("{} ({})", SUB_LOG_TARGET, self.bfc_client.get_chain_name()),
					Arc::new(SocketRelayMetadata::new(
						false,
						SocketEventStatus::try_from(msg.status)?,
						msg.req_id.sequence,
						Into::<u32>::into(msg.req_id.ChainIndex) as ChainId,
						Into::<u32>::into(msg.ins_code.ChainIndex) as ChainId,
						msg.params.to,
						false,
					)),
					self.debug_mode,
					self.handle.clone(),
				);
			}
		}

		// broadcast_poll's only side effect, queueing the poll, is its last step and cannot fail
		if crate::retry_default(|| self.bfc_client.blaze_activation()).await? {
			crate::retry_default(|| self.broadcast_poll(txid)).await?;
		}

		Ok(())
	}

	#[inline]
	fn is_target_event(&self, event_type: EventType) -> bool {
		event_type == self.target_event
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> SocketRelayBuilder<F, P, N> for OutboundHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_client(&self) -> Arc<EthClient<F, P, N>> {
		self.bfc_client.clone()
	}

	async fn build_transaction(
		&self,
		msg: Socket_Message,
		_: bool,
		_: ChainId,
	) -> Result<Option<BuiltRelayTransaction<N>>> {
		// the original msg must be used for building calldata
		let (signatures, is_external) = self.build_outbound_signatures(msg.clone()).await?;
		Ok(Some(BuiltRelayTransaction::new(self.build_poll_request(msg, signatures), is_external)))
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> BootstrapHandler for OutboundHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn get_chain_id(&self) -> ChainId {
		self.bfc_client.get_bitcoin_chain_id().unwrap()
	}

	fn bootstrap_shared_data(&self) -> Arc<BootstrapSharedData> {
		self.bootstrap_shared_data.clone()
	}

	async fn bootstrap(&self) -> Result<()> {
		unreachable!("unimplemented")
	}

	async fn get_bootstrap_events(&self) -> Result<(EventMessage, EventMessage)> {
		unreachable!("unimplemented")
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> XtRequester<F, P, N> for OutboundHandler<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn xt_request_sender(&self) -> Arc<XtRequestSender> {
		self.xt_request_sender.clone()
	}

	fn bfc_client(&self) -> Arc<EthClient<F, P, N>> {
		self.bfc_client.clone()
	}
}
