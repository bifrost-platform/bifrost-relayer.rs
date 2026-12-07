use std::{collections::BTreeMap, str::FromStr, sync::Arc};

use alloy::{
	network::Network,
	primitives::{Address as EvmAddress, B256, Bytes, keccak256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
};
use bitcoincore_rpc::{
	RpcApi,
	bitcoin::{Address, Amount, Psbt, Txid, hashes::sha256d::Hash},
	bitcoincore_rpc_json::GetRawTransactionResult,
};
use br_client::{
	btc::{failover::FailoverClient as BtcClient, handlers::XtRequester},
	eth::EthClient,
};
use br_primitives::{
	constants::{errors::INVALID_PERIODIC_SCHEDULE, schedule::BITCOIN_ROLLBACK_CHECK_SCHEDULE},
	contracts::socket_queue::{SocketQueueContract::rollback_requestReturn, SocketQueueInstance},
	substrate::{EthereumSignature, RollbackPollMessage, bifrost_runtime},
	tx::{SubmitRollbackPollMetadata, XtRequest, XtRequestMetadata, XtRequestSender},
	utils::sub_display_format,
};
use cron::Schedule;
use eyre::Result;
use serde::Deserialize;
use serde_json::Value;
use subxt::{utils::H256, utils::eth::AccountId20};

use crate::traits::PeriodicWorker;

const SUB_LOG_TARGET: &str = "rollback-verifier";

#[derive(Debug)]
/// (Bitcoin) Rollback request information.
pub struct RollbackRequest {
	/// The unsigned PSBT of the rollback request (in bytes).
	pub unsigned_psbt: Bytes,
	/// The registered user who attempts to request.
	pub who: EvmAddress,
	/// The Bitcoin transaction hash that contains the output.
	pub txid: Txid,
	/// The output index.
	pub vout: usize,
	/// The output destination address.
	pub to: Address,
	/// The output amount.
	pub amount: Amount,
	/// The current voting state of the request.
	pub votes: BTreeMap<EvmAddress, bool>,
	/// The current voting result of the request.
	pub is_approved: bool,
}

impl TryFrom<rollback_requestReturn> for RollbackRequest {
	type Error = eyre::Report;

	fn try_from(value: rollback_requestReturn) -> Result<Self> {
		if value._6.len() != value._7.len() {
			eyre::bail!("rollback request voters and votes differ in length");
		}
		let votes = value._6.into_iter().zip(value._7).collect();
		let mut txid = value._2;
		txid.reverse();

		Ok(Self {
			unsigned_psbt: value._0,
			who: value._1,
			txid: Txid::from_raw_hash(*Hash::from_bytes_ref(&txid)),
			vout: usize::from_str(&value._3.to_string())?,
			to: Address::from_str(&value._4)?.assume_checked(),
			amount: Amount::from_sat(u64::from_str(&value._5.to_string())?),
			votes,
			is_approved: value._8,
		})
	}
}

pub struct BitcoinRollbackVerifier<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// The Bitcoin client.
	btc_client: BtcClient,
	/// The Bifrost client.
	pub bfc_client: Arc<EthClient<F, P, N>>,
	/// The unsigned transaction message sender.
	xt_request_sender: Arc<XtRequestSender>,
	/// The periodic schedule.
	schedule: Schedule,
}

#[async_trait::async_trait]
impl<F, P, N: Network> RpcApi for BitcoinRollbackVerifier<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	async fn call<T: for<'a> Deserialize<'a> + Send>(
		&self,
		cmd: &str,
		args: &[Value],
	) -> bitcoincore_rpc::Result<T> {
		// retried and failed over by the client
		self.btc_client.call(cmd, args).await
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> XtRequester<F, P, N> for BitcoinRollbackVerifier<F, P, N>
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

#[async_trait::async_trait]
impl<F, P, N: Network> PeriodicWorker for BitcoinRollbackVerifier<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn schedule(&self) -> Schedule {
		self.schedule.clone()
	}

	async fn run(&mut self) -> Result<()> {
		loop {
			self.wait_until_next_time().await;

			if self.bfc_client.is_selected_relayer().await? {
				let pending_rollback_psbts = self.get_rollback_psbts().await?;

				log::info!(
					target: &self.bfc_client.get_chain_name(),
					"-[{}] 🔃 Pending rollback psbts: {:?}",
					sub_display_format(SUB_LOG_TARGET),
					pending_rollback_psbts.len()
				);

				for raw_psbt in pending_rollback_psbts {
					let psbt = Psbt::deserialize(&raw_psbt)?;
					let txid = B256::from_str(&psbt.unsigned_tx.compute_txid().to_string())?;
					// the request must exist
					let Some(request) = self.get_rollback_request(txid).await? else {
						continue;
					};
					// the request has already been approved
					if request.is_approved {
						continue;
					}

					let mut is_approved = false;

					match self.btc_client.get_raw_transaction_info(&request.txid, None).await {
						Ok(tx) => {
							if is_rollback_valid(&tx, &request) {
								is_approved = true;
							}
						},
						Err(_) => {
							// failed to fetch transaction
							log::warn!(
								target: &self.bfc_client.get_chain_name(),
								"-[{}] ⚠️  Failed to fetch rollback transaction: {}",
								sub_display_format(SUB_LOG_TARGET),
								&txid
							);
						},
					}

					// check if already submitted
					if let Some(vote) = request.votes.get(&self.bfc_client.address().await) {
						if *vote == is_approved {
							continue;
						}
					}

					// build payload
					let (call, metadata) = self.build_unsigned_tx(txid, is_approved).await?;
					self.request_send_transaction(
						call,
						XtRequestMetadata::SubmitRollbackPoll(metadata),
						SUB_LOG_TARGET,
					)
					.await;
				}
			}
		}
	}
}

impl<F, P, N: Network> BitcoinRollbackVerifier<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Instantiates a new `BitcoinRollbackVerifier` instance.
	pub fn new(
		btc_client: BtcClient,
		bfc_client: Arc<EthClient<F, P, N>>,
		xt_request_sender: Arc<XtRequestSender>,
	) -> Self {
		Self {
			btc_client,
			bfc_client,
			xt_request_sender,
			schedule: Schedule::from_str(BITCOIN_ROLLBACK_CHECK_SCHEDULE)
				.expect(INVALID_PERIODIC_SCHEDULE),
		}
	}

	/// Build the payload for the unsigned transaction. (`submit_rollback_poll()`)
	async fn build_payload(
		&self,
		txid: B256,
		is_approved: bool,
	) -> Result<(RollbackPollMessage<AccountId20>, EthereumSignature)> {
		let msg = RollbackPollMessage {
			authority_id: AccountId20(self.bfc_client.address().await.0.0),
			txid: H256::from(txid.0),
			is_approved,
		};
		let signature = self
			.bfc_client
			.sign_message(
				&[keccak256("RollbackPoll").as_slice(), txid.as_ref(), &[is_approved as u8]]
					.concat(),
			)
			.await?
			.into();

		Ok((msg, signature))
	}

	/// Build the calldata for the unsigned transaction. (`submit_rollback_poll()`)
	async fn build_unsigned_tx(
		&self,
		txid: B256,
		is_approved: bool,
	) -> Result<(XtRequest, SubmitRollbackPollMetadata)> {
		let (msg, signature) = self.build_payload(txid, is_approved).await?;
		let metadata = SubmitRollbackPollMetadata::new(txid, is_approved);

		Ok((
			XtRequest::SubmitRollbackPoll(
				bifrost_runtime::tx().btc_socket_queue().submit_rollback_poll(msg, signature),
			),
			metadata,
		))
	}

	/// Get the pending rollback PSBT's.
	async fn get_rollback_psbts(&self) -> Result<Vec<Bytes>> {
		Ok(self.socket_queue().rollback_psbts().call().await?)
	}

	/// Get the rollback information. `None` if the request does not exist (anymore), or holds
	/// values this relayer cannot read, which only a faulty chain state or RPC answer produces.
	async fn get_rollback_request(&self, txid: B256) -> Result<Option<RollbackRequest>> {
		let request = self.socket_queue().rollback_request(txid).call().await?;
		// the precompile answers a missing request with a default one (zero `who`, empty `to`)
		if request._1.is_zero() {
			return Ok(None);
		}
		match RollbackRequest::try_from(request) {
			Ok(request) => Ok(Some(request)),
			Err(error) => {
				log::warn!(
					target: &self.bfc_client.get_chain_name(),
					"-[{}] ⚠️  Skipping unreadable rollback request {}: {}",
					sub_display_format(SUB_LOG_TARGET),
					txid,
					error
				);
				Ok(None)
			},
		}
	}

	/// Get the `BtcSocketQueue` precompile contract instance.
	fn socket_queue(&self) -> &SocketQueueInstance<F, P, N> {
		self.bfc_client.protocol_contracts.socket_queue.as_ref().unwrap()
	}
}

/// Verifies whether the pending request information matches with on-chain data.
fn is_rollback_valid(tx: &GetRawTransactionResult, request: &RollbackRequest) -> bool {
	// at least 6 confirmations. bitcoind omits the field for a mempool-only transaction
	if tx.confirmations.unwrap_or(0) < 6 {
		return false;
	}
	// output[index] must exist
	let Some(output) = tx.vout.get(request.vout) else {
		return false;
	};
	// output.to and output.amount must match
	output.script_pub_key.address.as_ref() == Some(request.to.as_unchecked())
		&& output.value == request.amount
}

#[cfg(test)]
mod tests {
	use super::*;
	use alloy::primitives::U256;
	use bitcoincore_rpc::{
		bitcoin::{Wtxid, address::NetworkUnchecked, hashes::Hash as _},
		bitcoincore_rpc_json::{
			GetRawTransactionResultVout, GetRawTransactionResultVoutScriptPubKey,
		},
	};

	const TO: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";

	fn tx(confirmations: Option<u32>, outputs: u32) -> GetRawTransactionResult {
		let to: Address<NetworkUnchecked> = TO.parse().unwrap();
		GetRawTransactionResult {
			in_active_chain: None,
			hex: vec![],
			txid: Txid::all_zeros(),
			hash: Wtxid::all_zeros(),
			size: 0,
			vsize: 0,
			version: 2,
			locktime: 0,
			vin: vec![],
			vout: (0..outputs)
				.map(|n| GetRawTransactionResultVout {
					value: Amount::from_sat(10_000),
					n,
					script_pub_key: GetRawTransactionResultVoutScriptPubKey {
						asm: String::new(),
						desc: None,
						hex: vec![],
						req_sigs: None,
						type_: None,
						addresses: vec![],
						address: Some(to.clone()),
					},
				})
				.collect(),
			blockhash: None,
			confirmations,
			time: None,
			blocktime: None,
		}
	}

	fn request(vout: usize) -> RollbackRequest {
		RollbackRequest {
			unsigned_psbt: Bytes::new(),
			who: EvmAddress::repeat_byte(1),
			txid: Txid::all_zeros(),
			vout,
			to: Address::from_str(TO).unwrap().assume_checked(),
			amount: Amount::from_sat(10_000),
			votes: BTreeMap::new(),
			is_approved: false,
		}
	}

	#[test]
	fn rollback_needs_six_confirmations_and_an_existing_output() {
		assert!(is_rollback_valid(&tx(Some(6), 2), &request(1)));
		// vout == number of outputs used to index out of bounds and panic the task
		assert!(!is_rollback_valid(&tx(Some(6), 2), &request(2)));
		// bitcoind omits `confirmations` for a mempool-only transaction
		assert!(!is_rollback_valid(&tx(None, 2), &request(1)));
		assert!(!is_rollback_valid(&tx(Some(5), 2), &request(1)));
	}

	fn raw_request(to: &str, voters: usize, votes: usize) -> rollback_requestReturn {
		rollback_requestReturn {
			_0: Bytes::new(),
			_1: EvmAddress::repeat_byte(1),
			_2: B256::ZERO,
			_3: U256::from(1),
			_4: to.into(),
			_5: U256::from(10_000),
			_6: vec![EvmAddress::repeat_byte(2); voters],
			_7: vec![true; votes],
			_8: false,
		}
	}

	#[test]
	fn unreadable_rollback_requests_are_errors_not_panics() {
		assert!(RollbackRequest::try_from(raw_request(TO, 1, 1)).is_ok());
		// the precompile's answer for a request that no longer exists has an empty `to`
		assert!(RollbackRequest::try_from(raw_request("", 0, 0)).is_err());
		assert!(RollbackRequest::try_from(raw_request(TO, 2, 1)).is_err());
	}
}
