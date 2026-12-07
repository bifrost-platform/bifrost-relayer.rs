use crate::traits::PeriodicWorker;
use alloy::{
	network::Network as AlloyNetwork,
	primitives::{B256, Bytes, keccak256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
};
use br_client::{
	btc::{
		handlers::XtRequester,
		storage::keypair::{KeypairStorage, KeypairStorageT},
	},
	eth::EthClient,
};
use br_primitives::{
	constants::{errors::INVALID_PERIODIC_SCHEDULE, schedule::PSBT_SIGNER_SCHEDULE},
	substrate::{EthereumSignature, MigrationSequence, SignedPsbtMessage, bifrost_runtime},
	tx::{SubmitSignedPsbtMetadata, XtRequest, XtRequestMetadata, XtRequestSender},
	utils::{hash_bytes, sub_display_format},
};
use cron::Schedule;
use eyre::Result;
use miniscript::bitcoin::{Address as BtcAddress, EcdsaSighashType, Network, Psbt};
use std::{str::FromStr, sync::Arc};
use subxt::utils::eth::AccountId20;
use tokio::sync::RwLock;

const SUB_LOG_TARGET: &str = "psbt-signer";

/// The essential task that submits signed PSBT's.
pub struct PsbtSigner<F, P, N: AlloyNetwork>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// The Bifrost client.
	pub client: Arc<EthClient<F, P, N>>,
	/// The unsigned transaction message sender.
	xt_request_sender: Arc<XtRequestSender>,
	/// The public and private keypair local storage.
	keypair_storage: KeypairStorage,
	/// The migration sequence.
	migration_sequence: Arc<RwLock<MigrationSequence>>,
	/// The Bitcoin network.
	btc_network: Network,
	/// Loop schedule.
	schedule: Schedule,
}

impl<F, P, N: AlloyNetwork> PsbtSigner<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Instantiates a new `PsbtSigner` instance.
	pub fn new(
		client: Arc<EthClient<F, P, N>>,
		xt_request_sender: Arc<XtRequestSender>,
		keypair_storage: KeypairStorage,
		migration_sequence: Arc<RwLock<MigrationSequence>>,
		btc_network: Network,
	) -> Self {
		Self {
			client,
			xt_request_sender,
			keypair_storage,
			migration_sequence,
			btc_network,
			schedule: Schedule::from_str(PSBT_SIGNER_SCHEDULE).expect(INVALID_PERIODIC_SCHEDULE),
		}
	}

	/// Get the pending unsigned PSBT's (in bytes)
	async fn get_unsigned_psbts(&self) -> Result<Vec<Bytes>> {
		let socket_queue = self.client.protocol_contracts.socket_queue.as_ref().unwrap();
		let res = socket_queue.unsigned_psbts().call().await?;
		Ok(res)
	}

	/// Verify whether the current relayer is an executive.
	///
	/// PSBT signing must only be performed by relay executives of the current round.
	/// Note that the `relay_executives` precompile holds only the realtime (current) members.
	/// During vault migration, when the new executive set is being established
	/// (members replaced, removed, or added), the round *before* migration must be
	/// used to identify who is authorized to sign — not the incoming round's members.
	async fn is_relay_executive(&self) -> Result<bool> {
		let round = self.get_current_round().await?;
		let registration_pool = self.client.protocol_contracts.registration_pool.as_ref().unwrap();
		let relay_executives = registration_pool.relay_executives(round).call().await?;
		Ok(relay_executives.contains(&self.client.address().await))
	}

	/// Build the payload for the unsigned transaction. (`submit_signed_psbt()`)
	async fn build_payload(
		&self,
		unsigned_psbt: &mut Psbt,
	) -> Result<Option<(SignedPsbtMessage<AccountId20>, EthereumSignature)>> {
		match *self.migration_sequence.read().await {
			MigrationSequence::Normal => {},
			MigrationSequence::SetExecutiveMembers | MigrationSequence::PrepareNextSystemVault => {
				return Ok(None);
			},
			MigrationSequence::UTXOTransfer => {
				// Ensure that the unsigned transaction is for the system vault.
				let system_vault =
					self.get_system_vault(self.get_current_round().await? + 1).await?;
				// an output without an address (e.g. OP_RETURN) is not the system vault either
				if !unsigned_psbt.unsigned_tx.output.iter().all(|x| {
					BtcAddress::from_script(x.script_pubkey.as_script(), self.btc_network)
						.is_ok_and(|address| address == system_vault)
				}) {
					br_primitives::log_and_capture!(
						warn,
						&self.client.get_chain_name(),
						SUB_LOG_TARGET,
						"❕ Only transfer to new system vault is allowed on `UTXOTransfer` sequence: {:?}",
						unsigned_psbt
					);

					return Ok(None);
				}
			},
		};

		// A PSBT input can ask for another sighash type, e.g. NONE|ANYONECANPAY, whose signature
		// stays valid with any outputs. The chain builds vault PSBTs for SIGHASH_ALL only.
		if !commits_to_whole_transaction(unsigned_psbt) {
			br_primitives::log_and_capture!(
				warn,
				&self.client.get_chain_name(),
				SUB_LOG_TARGET,
				"❕ Refusing to sign a PSBT with a sighash type other than ALL: {}",
				unsigned_psbt.unsigned_tx.compute_txid()
			);
			return Ok(None);
		}

		let mut psbt = unsigned_psbt.clone();
		if self.keypair_storage.sign_psbt(&mut psbt).await {
			let signed_psbt = psbt.serialize();

			if self
				.is_signed_psbt_submitted(
					B256::from_str(&psbt.unsigned_tx.compute_txid().to_string()).unwrap(),
					signed_psbt.clone(),
				)
				.await?
			{
				return Ok(None);
			}

			let msg = SignedPsbtMessage {
				authority_id: AccountId20(self.client.address().await.0.0),
				unsigned_psbt: unsigned_psbt.serialize(),
				signed_psbt: signed_psbt.clone(),
			};
			let signature = self
				.client
				.sign_message(&[keccak256("SignedPsbt").as_slice(), signed_psbt.as_ref()].concat())
				.await?
				.into();
			return Ok(Some((msg, signature)));
		}
		log::warn!(
			target: &self.client.get_chain_name(),
			"-[{}] 🔐 PSBT not signed (no key of this relayer, or an unreadable one; see the keystore log): {}",
			sub_display_format(SUB_LOG_TARGET),
			hash_bytes(&psbt.serialize())
		);
		Ok(None)
	}

	/// Build the calldata for the unsigned transaction. (`submit_signed_psbt()`)
	async fn build_unsigned_tx(
		&self,
		unsigned_psbt: &mut Psbt,
	) -> Result<Option<(XtRequest, SubmitSignedPsbtMetadata)>> {
		if let Some((msg, signature)) = self.build_payload(unsigned_psbt).await? {
			let metadata = SubmitSignedPsbtMetadata::new(hash_bytes(&msg.unsigned_psbt));
			return Ok(Some((
				XtRequest::SubmitSignedPsbt(
					bifrost_runtime::tx().btc_socket_queue().submit_signed_psbt(msg, signature),
				),
				metadata,
			)));
		}
		Ok(None)
	}

	/// Get the system vault address.
	async fn get_system_vault(&self, round: u32) -> Result<BtcAddress> {
		let registration_pool = self.client.protocol_contracts.registration_pool.as_ref().unwrap();
		let system_vault = registration_pool
			.vault_address(*registration_pool.address(), round)
			.call()
			.await?;

		Ok(BtcAddress::from_str(&system_vault)?.assume_checked())
	}

	/// Get the current round number.
	async fn get_current_round(&self) -> Result<u32> {
		let registration_pool = self.client.protocol_contracts.registration_pool.as_ref().unwrap();
		Ok(registration_pool.current_round().call().await?)
	}

	async fn is_signed_psbt_submitted(&self, txid: B256, psbt: Vec<u8>) -> Result<bool> {
		let socket_queue = self.client.protocol_contracts.socket_queue.as_ref().unwrap();
		let res = socket_queue
			.is_signed_psbt_submitted(txid, Bytes::from(psbt), self.client.address().await)
			.call()
			.await?;
		Ok(res)
	}
}

#[async_trait::async_trait]
impl<F, P, N: AlloyNetwork> XtRequester<F, P, N> for PsbtSigner<F, P, N>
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
impl<F, P, N: AlloyNetwork> PeriodicWorker for PsbtSigner<F, P, N>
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

			if self.is_relay_executive().await? {
				let unsigned_psbts = self.get_unsigned_psbts().await?;
				log::info!(
					target: &self.client.get_chain_name(),
					"-[{}] 🔐 {} unsigned PSBT exists.",
					sub_display_format(SUB_LOG_TARGET),
					unsigned_psbts.len()
				);

				for unsigned_psbt in unsigned_psbts {
					let mut unsigned_psbt = match Psbt::deserialize(&unsigned_psbt) {
						Ok(psbt) => psbt,
						Err(error) => {
							log::warn!(
								target: &self.client.get_chain_name(),
								"-[{}] ⚠️  Skipping undecodable PSBT: {}",
								sub_display_format(SUB_LOG_TARGET),
								error
							);
							continue;
						},
					};
					// Build the unsigned transaction.
					if let Some((call, metadata)) =
						self.build_unsigned_tx(&mut unsigned_psbt).await?
					{
						// Send the unsigned transaction.
						self.request_send_transaction(
							call,
							XtRequestMetadata::SubmitSignedPsbt(metadata),
							SUB_LOG_TARGET,
						)
						.await;
					}
				}
			}
		}
	}
}

/// Whether every input signs the whole transaction: no sighash type (the default, ALL) or
/// SIGHASH_ALL.
fn commits_to_whole_transaction(psbt: &Psbt) -> bool {
	psbt.inputs.iter().all(|input| {
		input
			.sighash_type
			.is_none_or(|ty| ty.ecdsa_hash_ty() == Ok(EcdsaSighashType::All))
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use miniscript::bitcoin::{
		Transaction, TxIn, absolute::LockTime, psbt::PsbtSighashType, transaction::Version,
	};

	fn psbt(sighash_types: &[Option<EcdsaSighashType>]) -> Psbt {
		let tx = Transaction {
			version: Version::TWO,
			lock_time: LockTime::ZERO,
			input: vec![TxIn::default(); sighash_types.len()],
			output: vec![],
		};
		let mut psbt = Psbt::from_unsigned_tx(tx).unwrap();
		for (input, ty) in psbt.inputs.iter_mut().zip(sighash_types) {
			input.sighash_type = ty.map(PsbtSighashType::from);
		}
		psbt
	}

	#[test]
	fn only_sighash_all_is_signed() {
		assert!(commits_to_whole_transaction(&psbt(&[None, Some(EcdsaSighashType::All)])));
		for other in [
			EcdsaSighashType::None,
			EcdsaSighashType::Single,
			EcdsaSighashType::AllPlusAnyoneCanPay,
			EcdsaSighashType::NonePlusAnyoneCanPay,
		] {
			assert!(!commits_to_whole_transaction(&psbt(&[None, Some(other)])), "{other:?}");
		}
	}
}
