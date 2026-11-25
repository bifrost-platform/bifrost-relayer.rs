use alloy::{
	network::Network,
	primitives::{B256, BlockNumber, ChainId, keccak256},
	providers::{Provider, WalletProvider, fillers::TxFiller},
	rpc::types::{Filter, Log, SyncStatus},
};
use eyre::Result;
use std::{
	collections::{BTreeMap, HashMap},
	sync::Arc,
};
use tokio::{
	sync::{
		broadcast::{self, Receiver, Sender},
		watch,
	},
	time::{Duration, interval, sleep},
};
use tokio_stream::{StreamExt, wrappers::IntervalStream};

use br_primitives::{
	bootstrap::BootstrapSharedData, constants::tx::PROVIDER_STALE_HEAD_TIMEOUT_MS,
	eth::BootstrapState, utils::sub_display_format,
};

use super::{EthClient, traits::BootstrapHandler};
use crate::failover::HeadMonitor;

#[derive(Clone, Debug)]
/// The message format passed through the block channel.
pub struct EventMessage {
	/// The processed block number.
	pub block_number: u64,
	/// The detected transaction logs from the target contracts.
	pub event_logs: Vec<Log>,
}

impl EventMessage {
	pub fn new(block_number: u64, event_logs: Vec<Log>) -> Self {
		Self { block_number, event_logs }
	}
}

/// The message receiver connected to the block channel.
pub struct EventReceiver {
	/// The chain ID of the block channel.
	pub id: ChainId,
	/// The message receiver.
	pub receiver: Receiver<EventMessage>,
}

impl EventReceiver {
	pub fn new(id: ChainId, receiver: Receiver<EventMessage>) -> Self {
		Self { id, receiver }
	}
}

const SUB_LOG_TARGET: &str = "event-manager";

/// How far (in blocks) a provider's head may trail the last scanned block, at least, before the
/// provider is considered behind. Absorbs load-balanced backends that are a few blocks apart.
const MIN_HEAD_LAG_TOLERANCE: u64 = 5;

/// How far a head may be ahead of the scan cursor, beyond one log batch, before it is checked,
/// and how far below the head that check looks. Fixed rather than derived from the operator's
/// confirmations: the looked-up block is always unscanned, and a backend lagging fewer blocks
/// always passes. See `head_needs_check`.
const MAX_UNVERIFIED_HEAD_ADVANCE: u64 = 100;

/// The essential task that listens and handle new events.
pub struct EventManager<F, P, N: Network>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// The ethereum client for the connected chain.
	pub client: Arc<EthClient<F, P, N>>,
	/// The channel sending event messages.
	pub sender: Sender<EventMessage>,
	/// The latest scanned block number. Unlike `sender`, this is updated for every scanned batch
	/// even when no target logs were found, so subscribers that only need a "new block" tick
	/// (e.g. `SocketOnflightHandler`) can reuse this manager as their single polling source
	/// instead of running their own RPC loop or subscription. A `watch` channel is used on
	/// purpose: it coalesces bursts (e.g. catch-up after a provider stall) into one wake-up,
	/// since such subscribers only care about the latest state.
	pub block_sender: watch::Sender<u64>,
	/// The block waiting for enough confirmations.
	waiting_block: u64,
	/// The block waiting to be (re-)scanned by the confirmed-log backstop loop. Trails
	/// `waiting_block` by `block_confirmations` blocks. See `process_confirmed_block`.
	confirmed_waiting_block: u64,
	/// Count of target logs already broadcast by `process_new_block`, per `log_key`, bucketed
	/// by block number so entries can be evicted once `process_confirmed_block` will never
	/// revisit that block again. Counting rather than just tracking presence means identical
	/// logs of one transaction are still backfilled if only some of them were seen live.
	broadcast_log_counts: BTreeMap<u64, HashMap<(B256, B256), usize>>,
	/// Rotates away from a provider whose head is behind or stuck.
	head_monitor: HeadMonitor,
	/// The bootstrap shared data.
	bootstrap_shared_data: Arc<BootstrapSharedData>,
	/// The flag whether the relayer has enabled self balance synchronization. This field will be
	/// enabled when prometheus exporter is enabled.
	is_balance_sync_enabled: bool,
}

impl<F, P, N: Network> EventManager<F, P, N>
where
	F: TxFiller<N> + WalletProvider<N>,
	P: Provider<N>,
{
	/// Instantiates a new `EventManager` instance.
	pub fn new(
		client: Arc<EthClient<F, P, N>>,
		bootstrap_shared_data: Arc<BootstrapSharedData>,
		is_balance_sync_enabled: bool,
	) -> Self {
		let (sender, _receiver) = broadcast::channel(512);
		let (block_sender, _block_receiver) = watch::channel(0u64);
		let head_monitor = HeadMonitor::new(
			Duration::from_millis(PROVIDER_STALE_HEAD_TIMEOUT_MS),
			client.metadata.block_confirmations.max(MIN_HEAD_LAG_TOLERANCE),
		);
		Self {
			client,
			sender,
			block_sender,
			waiting_block: 0u64,
			confirmed_waiting_block: 0u64,
			broadcast_log_counts: BTreeMap::new(),
			head_monitor,
			bootstrap_shared_data,
			is_balance_sync_enabled,
		}
	}

	/// Initialize event manager.
	async fn initialize(&mut self) -> Result<()> {
		self.client.verify_chain_id().await?;

		// initialize waiting block to the latest block + 1
		let latest_block = self.client.get_block_number().await?;
		self.waiting_block = latest_block.saturating_add(1u64);
		// the confirmed-log backstop loop starts from the same point and will naturally
		// trail `waiting_block` once it starts gating on `block_confirmations`.
		self.confirmed_waiting_block = self.waiting_block;
		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] 💤 Idle, best: #{:?}",
			sub_display_format(SUB_LOG_TARGET),
			latest_block
		);

		if self.is_balance_sync_enabled {
			self.client.sync_balance().await?;
		}
		Ok(())
	}

	/// Starts the event manager. Reads every new mined block of the connected chain and starts to
	/// publish to the event channel.
	pub async fn run(&mut self) -> Result<()> {
		self.wait_for_all_chains_bootstrapped().await?;

		let mut stream = IntervalStream::new(interval(Duration::from_millis(
			self.client.metadata.call_interval,
		)));

		while (stream.next().await).is_some() {
			let latest_block = self.client.get_block_number().await?;
			// a head far beyond the scan cursor is taken only once the blocks near it are seen to
			// exist. A bogus one (a faulty endpoint) would have the live scan below ask, without
			// yielding, for blocks that do not exist, and move its cursor past them on empty
			// answers. The lookup stays MAX_UNVERIFIED_HEAD_ADVANCE below the head, which the
			// condition keeps beyond the cursor: load-balanced backends lag by some blocks.
			if head_needs_check(
				latest_block,
				self.waiting_block,
				self.client.metadata.get_logs_batch_size,
			) && self
				.client
				.get_block(latest_block.saturating_sub(MAX_UNVERIFIED_HEAD_ADVANCE).into())
				.hashes()
				.await?
				.is_none()
			{
				let reason = format!("head #{latest_block} is beyond the blocks it can serve");
				log::warn!(
					target: &self.client.get_chain_name(),
					"-[{}] ⚠️  Skipping this tick: {}",
					sub_display_format(SUB_LOG_TARGET),
					reason,
				);
				self.client.failover().rotate(&reason, Duration::ZERO);
				continue;
			}
			self.head_monitor.check(
				self.client.failover(),
				latest_block,
				self.waiting_block.saturating_sub(1u64),
			);
			while self.is_batch_ready(latest_block) {
				self.process_new_block().await?;

				if self.is_balance_sync_enabled {
					self.client.sync_balance().await?;
				}
			}
			while self.is_confirmed_batch_ready(latest_block) {
				if !self.process_confirmed_block().await? {
					break;
				}
			}
		}

		Ok(())
	}

	/// Builds the `eth_getLogs` address filter shared by the live and confirmed-log scans.
	fn build_log_filter(&self, from: u64, to: u64) -> Filter {
		let contracts = &self.client.protocol_contracts;
		let mut addresses = vec![*contracts.socket.address()];
		if let Some(ls) = &contracts.legacy_socket {
			addresses.push(*ls.address());
		}
		if let Some(bs) = &contracts.bitcoin_socket {
			addresses.push(*bs.address());
		}
		Filter::new()
			.from_block(BlockNumber::from(from))
			.to_block(BlockNumber::from(to))
			.address(addresses)
	}

	/// Process the new block and verifies if any events emitted from the target contracts.
	/// Note: Events are broadcast immediately without waiting for block confirmations.
	/// Handlers that need confirmation (e.g., SocketRelayHandler) should implement their own
	/// waiting logic. `process_confirmed_block` is the backstop for events this immediate scan
	/// misses (e.g. a shallow reorg at the tip, or an RPC endpoint that hasn't indexed the block
	/// on every backend yet).
	async fn process_new_block(&mut self) -> Result<()> {
		let from = self.waiting_block;
		let to = from.saturating_add(self.client.metadata.get_logs_batch_size.saturating_sub(1u64));

		if from < to {
			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] ✨ Imported #({:?} … {:?})",
				sub_display_format(SUB_LOG_TARGET),
				from,
				to
			);
		} else {
			log::info!(
				target: &self.client.get_chain_name(),
				"-[{}] ✨ Imported #{:?}",
				sub_display_format(SUB_LOG_TARGET),
				self.waiting_block
			);
		}

		let filter = self.build_log_filter(from, to);

		let target_logs = self.client.get_logs(&filter).await?;
		if !target_logs.is_empty() {
			for log in &target_logs {
				*self
					.broadcast_log_counts
					.entry(log.block_number.unwrap_or(from))
					.or_default()
					.entry(log_key(log))
					.or_insert(0) += 1;
			}
			self.sender.send(EventMessage::new(self.waiting_block, target_logs)).unwrap();
		}

		self.increment_waiting_block(to);
		// Always announce the newest scanned block, even with no subscribers attached.
		self.block_sender.send_replace(to);

		Ok(())
	}

	/// Re-scans a block range that has already accumulated `block_confirmations`
	/// confirmations, as a backstop against events `process_new_block` missed on its
	/// unconfirmed, immediate `get_logs` call (see `missed_logs`). Backfilled logs go through
	/// the same channel — downstream handlers cannot tell a backfilled log apart from one seen
	/// live, and re-sending an already-processed log is a harmless no-op there (poll-filter /
	/// on-flight checks are idempotent against on-chain state).
	async fn process_confirmed_block(&mut self) -> Result<bool> {
		let from = self.confirmed_waiting_block;
		let to = from.saturating_add(self.client.metadata.get_logs_batch_size.saturating_sub(1u64));

		// This scan is what recovers whatever the live scan missed, so it moves past `to` only
		// once `to` is seen to exist. After a failover switch the logs may come from an endpoint
		// behind the head this tick planned on, which can answer an empty array for blocks it
		// does not have yet. Returns `false` (asked again next tick) otherwise.
		// shortcut: the block lookup and get_logs are separate requests, so a switch between
		// exactly those two can still slip through; closing that needs per-endpoint requests.
		if self.client.get_block(to.into()).hashes().await?.is_none() {
			log::warn!(
				target: &self.client.get_chain_name(),
				"-[{}] ⚠️  Block #{:?} not served yet, confirmed scan of #({:?} … {:?}) waits for the next tick",
				sub_display_format(SUB_LOG_TARGET),
				to,
				from,
				to,
			);
			return Ok(false);
		}

		let filter = self.build_log_filter(from, to);
		let target_logs = self.client.get_logs(&filter).await?;
		let missed_logs = missed_logs(&self.broadcast_log_counts, target_logs, from);

		if !missed_logs.is_empty() {
			log::warn!(
				target: &self.client.get_chain_name(),
				"-[{}] 🩹 Recovered {} event(s) missed by the live scan in block range #({:?} … {:?}), backfilling",
				sub_display_format(SUB_LOG_TARGET),
				missed_logs.len(),
				from,
				to,
			);
			self.sender.send(EventMessage::new(from, missed_logs)).unwrap();
		}

		// These blocks will never be revisited by this loop again; the counts recorded for
		// them are no longer needed for dedup.
		self.broadcast_log_counts.retain(|&block, _| block > to);

		self.confirmed_waiting_block = to.saturating_add(1u64);

		Ok(true)
	}

	/// Increment the waiting block.
	fn increment_waiting_block(&mut self, to: u64) {
		self.waiting_block = to.saturating_add(1u64);
		br_metrics::set_block_height(&self.client.get_chain_name(), self.waiting_block);
	}

	/// Verifies if the next batch of blocks has fully mined and is ready to process.
	/// Note: This does not wait for confirmations, only for `get_logs_batch_size` blocks to
	/// exist, so the `eth_getLogs` batch range never reaches past the chain head. Handlers that
	/// need confirmation (e.g., SocketRelayHandler) implement their own waiting logic.
	#[inline]
	fn is_batch_ready(&self, latest_block: u64) -> bool {
		if self.waiting_block > latest_block {
			// difference is greater than 100 blocks
			// if it suddenly rollbacked to an old block
			if self.waiting_block > latest_block + 100 {
				br_primitives::log_and_capture_simple!(
					warn,
					"⚠️ [{}] Block rollbacked. From #{:?} to #{:?}",
					self.client.get_chain_name(),
					self.waiting_block,
					latest_block
				);
			}
			return false;
		}
		let to = self
			.waiting_block
			.saturating_add(self.client.metadata.get_logs_batch_size.saturating_sub(1u64));
		latest_block >= to
	}

	/// Verifies if the next batch of blocks has accumulated `block_confirmations`
	/// confirmations and is ready for `process_confirmed_block` to (re-)scan.
	#[inline]
	fn is_confirmed_batch_ready(&self, latest_block: u64) -> bool {
		let safe_latest = latest_block.saturating_sub(self.client.metadata.block_confirmations);
		if self.confirmed_waiting_block > safe_latest {
			return false;
		}
		let to = self
			.confirmed_waiting_block
			.saturating_add(self.client.metadata.get_logs_batch_size.saturating_sub(1u64));
		safe_latest >= to
	}

	/// Bootstrap phase 0-1.
	async fn wait_provider_sync(&self) -> Result<()> {
		let mut is_first_check = true;
		loop {
			match self.client.syncing().await {
				Ok(SyncStatus::None) => {
					break;
				},
				Ok(SyncStatus::Info(status)) => {
					if is_first_check {
						br_primitives::log_and_capture_simple!(
							warn,
							"⚙️  Syncing: #{:?}, Highest: #{:?} ({} relayer:{})",
							status.current_block,
							status.highest_block,
							self.client.get_chain_name(),
							self.client.address().await
						);
						is_first_check = false;
					}
					log::info!(
						target: &self.client.get_chain_name(),
						"-[{}] ⚙️  Syncing: #{:?}, Highest: #{:?}",
						sub_display_format(SUB_LOG_TARGET),
						status.current_block,
						status.highest_block,
					);
				},
				Err(_) => {
					break;
				},
			}
			sleep(Duration::from_millis(3000)).await;
		}
		self.set_bootstrap_state(BootstrapState::FlushingStalledTransactions).await;
		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] ⚙️  [Bootstrap mode] NodeSyncing → FlushingStalledTransactions",
			sub_display_format(SUB_LOG_TARGET),
		);
		Ok(())
	}

	/// Bootstrap phase 0-2.
	async fn initial_flushing(&self) {
		if let Err(e) = self.client.flush_stalled_transactions().await {
			br_primitives::log_and_capture_simple!(
				error,
				"⚠️ [{}] Failed to flush stalled transactions: {}",
				self.client.get_chain_name(),
				e
			);
		}
		self.set_bootstrap_state(BootstrapState::BootstrapRoundUpPhase1).await;

		log::info!(
			target: &self.client.get_chain_name(),
			"-[{}] ⚙️  [Bootstrap mode] FlushingStalledTransactions → BootstrapRoundUpPhase1",
			sub_display_format(SUB_LOG_TARGET),
		);
	}

	/// Bootstrap phase 0-1, 0-2.
	pub async fn bootstrap_0(&mut self) {
		self.initialize().await.unwrap();
		let should_bootstrap = self.is_before_bootstrap_state(BootstrapState::NormalStart).await;
		if should_bootstrap {
			self.wait_provider_sync().await.unwrap();
			self.initial_flushing().await;
		}
	}
}

#[async_trait::async_trait]
impl<F, P, N: Network> BootstrapHandler for EventManager<F, P, N>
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
		Ok(())
	}

	async fn get_bootstrap_events(&self) -> Result<Vec<Log>> {
		Ok(vec![])
	}
}

/// Identifies a log for the dedup between the live scan and the confirmed-block backstop: by
/// transaction and content (address, topics, data), not by log index, which changes when a
/// reorg re-mines the transaction into a differently composed block. The content is part of
/// the key because a re-mine can also change what the transaction emits (a request's sequence
/// is assigned at execution); that must count as a new event (see `verify_event_on_chain`).
fn log_key(log: &Log) -> (B256, B256) {
	let data = &log.inner.data;
	let mut content = log.address().to_vec();
	for topic in data.topics() {
		content.extend_from_slice(topic.as_slice());
	}
	content.extend_from_slice(&data.data);
	(log.transaction_hash.unwrap_or_default(), keccak256(content))
}

/// The logs of a confirmed block range that the live scan broadcast fewer times than they
/// occur, grouped by `(block_number, log_key)`.
fn missed_logs(
	broadcast: &BTreeMap<u64, HashMap<(B256, B256), usize>>,
	logs: Vec<Log>,
	from: u64,
) -> Vec<Log> {
	let mut grouped: BTreeMap<(u64, (B256, B256)), Vec<Log>> = BTreeMap::new();
	for log in logs {
		grouped
			.entry((log.block_number.unwrap_or(from), log_key(&log)))
			.or_default()
			.push(log);
	}
	grouped
		.into_iter()
		.filter(|((block, key), logs)| {
			logs.len() > broadcast.get(block).and_then(|keys| keys.get(key)).copied().unwrap_or(0)
		})
		.flat_map(|(_, logs)| logs)
		.collect()
}

/// Whether `head` leads the scan cursor `waiting` by more than ordinary ticks do. The live scan
/// only moves once a whole batch is out, so the head routinely leads it by up to `batch` blocks.
fn head_needs_check(head: u64, waiting: u64, batch: u64) -> bool {
	head > waiting.saturating_add(batch).saturating_add(MAX_UNVERIFIED_HEAD_ADVANCE)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn log(block: u64, tx: u8, data: &str) -> Log {
		serde_json::from_value(serde_json::json!({
			"address": "0x24d0fff5601e50647f791607b1c2b6c1e0360326",
			"topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"],
			"data": data,
			"blockNumber": format!("{block:#x}"),
			"blockHash": "0x0000000000000000000000000000000000000000000000000000000000000001",
			"transactionHash": format!("{:#066x}", tx),
			"transactionIndex": "0x0",
			"logIndex": "0x0",
			"removed": false,
		}))
		.unwrap()
	}

	fn broadcast(logs: &[Log]) -> BTreeMap<u64, HashMap<(B256, B256), usize>> {
		let mut counts: BTreeMap<u64, HashMap<(B256, B256), usize>> = BTreeMap::new();
		for log in logs {
			*counts
				.entry(log.block_number.unwrap())
				.or_default()
				.entry(log_key(log))
				.or_insert(0) += 1;
		}
		counts
	}

	#[test]
	fn logs_seen_live_are_not_backfilled() {
		let live = [log(5, 1, "0x05"), log(5, 2, "0x06")];
		assert!(missed_logs(&broadcast(&live), live.to_vec(), 5).is_empty());
	}

	#[test]
	fn a_same_height_re_mine_with_new_content_is_backfilled() {
		// live: tx 1 carried request seq 5; after a reorg at the same height it carries seq 6
		let counts = broadcast(&[log(5, 1, "0x05")]);
		let missed = missed_logs(&counts, vec![log(5, 1, "0x06")], 5);
		assert_eq!(missed.len(), 1);
		assert_eq!(missed[0].inner.data.data.as_ref(), [0x06]);
	}

	#[test]
	fn a_log_missed_live_is_backfilled() {
		let counts = broadcast(&[log(5, 1, "0x05")]);
		let missed = missed_logs(&counts, vec![log(5, 1, "0x05"), log(6, 2, "0x07")], 5);
		assert_eq!(missed.len(), 1);
		assert_eq!(missed[0].block_number, Some(6));
	}

	#[test]
	fn only_an_unusual_head_lead_is_checked() {
		// batch 150: between batches the head leads the cursor by up to 149
		assert!(!head_needs_check(1_149, 1_000, 150));
		assert!(!head_needs_check(1_250, 1_000, 150));
		assert!(head_needs_check(1_251, 1_000, 150));
		// catching up after downtime, or a bogus far-future head
		assert!(head_needs_check(5_000, 1_000, 150));
		assert!(head_needs_check(u64::MAX, 1_000, 1));
	}
}
