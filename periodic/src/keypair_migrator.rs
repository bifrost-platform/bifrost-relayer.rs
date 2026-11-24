use crate::traits::PeriodicWorker;

use alloy::{
	network::Network,
	providers::{Provider, WalletProvider, fillers::TxFiller},
};
use br_client::{
	btc::storage::keypair::{KeypairStorage, KeypairStorageT},
	eth::EthClient,
};
use br_primitives::{
	constants::{schedule::MIGRATION_DETECTOR_SCHEDULE, tx::DEFAULT_CALL_RETRY_INTERVAL_MS},
	substrate::{
		CustomConfig, MigrationSequence,
		bifrost_runtime::{
			self, btc_registration_pool::storage::service_state::Output as ServiceState,
		},
		initialize_sub_client,
	},
};
use cron::Schedule;
use eyre::Result;
use std::{str::FromStr, sync::Arc, time::Duration};
use subxt::OnlineClient;
use tokio::sync::RwLock;

pub struct KeypairMigrator<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	sub_client: Option<OnlineClient<CustomConfig>>,
	bfc_client: Arc<EthClient<F, P, N>>,
	migration_sequence: Arc<RwLock<MigrationSequence>>,
	keypair_storage: KeypairStorage,
	schedule: Schedule,
}

impl<F, P, N: Network> KeypairMigrator<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Instantiates a new `KeypairMigrator` instance.
	pub fn new(
		bfc_client: Arc<EthClient<F, P, N>>,
		migration_sequence: Arc<RwLock<MigrationSequence>>,
		keypair_storage: KeypairStorage,
	) -> Self {
		Self {
			sub_client: None,
			bfc_client,
			migration_sequence,
			keypair_storage,
			schedule: Schedule::from_str(MIGRATION_DETECTOR_SCHEDULE).unwrap(),
		}
	}

	async fn initialize(&mut self) {
		// this task has no restart loop, so retry here instead of returning (or panicking)
		let sub_client = loop {
			match initialize_sub_client(self.bfc_client.get_url()).await {
				Ok(sub_client) => break sub_client,
				Err(error) => {
					log::error!(
						target: &self.bfc_client.get_chain_name(),
						"-[keypair-migrator] {error}. Retrying in {DEFAULT_CALL_RETRY_INTERVAL_MS} ms",
					);
					tokio::time::sleep(Duration::from_millis(DEFAULT_CALL_RETRY_INTERVAL_MS)).await;
				},
			}
		};
		self.sub_client = Some(sub_client);

		match self.get_service_state().await {
			ServiceState::Normal
			| MigrationSequence::SetExecutiveMembers
			| ServiceState::UTXOTransfer => {
				self.keypair_storage.load(self.get_current_round().await).await;
			},
			ServiceState::PrepareNextSystemVault => {
				self.keypair_storage.load(self.get_current_round().await + 1).await;
			},
		}
	}

	/// Get the current round number.
	async fn get_current_round(&self) -> u32 {
		loop {
			match self.sub_client.as_ref().unwrap().at_current_block().await {
				Ok(at) => {
					let storage = at.storage();
					match storage
						.try_fetch(
							bifrost_runtime::storage().btc_registration_pool().current_round(),
							(),
						)
						.await
					{
						Ok(Some(round)) => match round.decode() {
							Ok(round) => return round,
							Err(_) => {
								tokio::time::sleep(Duration::from_millis(
									DEFAULT_CALL_RETRY_INTERVAL_MS,
								))
								.await;
								continue;
							},
						},
						Ok(None) => {
							unreachable!("The current round number should always be available.")
						},
						Err(_) => {
							tokio::time::sleep(Duration::from_millis(
								DEFAULT_CALL_RETRY_INTERVAL_MS,
							))
							.await;
							continue;
						},
					}
				},
				Err(_) => {
					tokio::time::sleep(Duration::from_millis(DEFAULT_CALL_RETRY_INTERVAL_MS)).await;
					continue;
				},
			}
		}
	}

	/// Fetch the latest service state from the storage.
	async fn get_service_state(&self) -> ServiceState {
		loop {
			match self.sub_client.as_ref().unwrap().at_current_block().await {
				Ok(at) => {
					let storage = at.storage();
					match storage
						.try_fetch(
							bifrost_runtime::storage().btc_registration_pool().service_state(),
							(),
						)
						.await
					{
						Ok(Some(state)) => match state.decode() {
							Ok(state) => return state,
							Err(_) => {
								tokio::time::sleep(Duration::from_millis(
									DEFAULT_CALL_RETRY_INTERVAL_MS,
								))
								.await;
								continue;
							},
						},
						Ok(None) => {
							unreachable!("The service state should always be available.")
						},
						Err(_) => {
							tokio::time::sleep(Duration::from_millis(
								DEFAULT_CALL_RETRY_INTERVAL_MS,
							))
							.await;
							continue;
						},
					}
				},
				Err(_) => {
					tokio::time::sleep(Duration::from_millis(DEFAULT_CALL_RETRY_INTERVAL_MS)).await;
					continue;
				},
			}
		}
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> PeriodicWorker for KeypairMigrator<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	fn schedule(&self) -> Schedule {
		self.schedule.clone()
	}

	async fn run(&mut self) -> Result<()> {
		self.initialize().await;

		loop {
			// Fetch the latest service state from the storage.
			{
				let service_state = self.get_service_state().await;

				let mut write_lock = self.migration_sequence.write().await;
				match *write_lock {
					MigrationSequence::Normal | MigrationSequence::SetExecutiveMembers => {
						if service_state == ServiceState::PrepareNextSystemVault {
							self.keypair_storage.load(self.get_current_round().await + 1).await;
						}
					},
					MigrationSequence::PrepareNextSystemVault => {
						if service_state == ServiceState::UTXOTransfer {
							self.keypair_storage.load(self.get_current_round().await).await;
						}
					},
					MigrationSequence::UTXOTransfer => {
						if service_state == ServiceState::Normal {
							self.keypair_storage.load(self.get_current_round().await).await;
						}
					},
				}
				*write_lock = service_state;
			}

			self.wait_until_next_time().await;
		}
	}
}
