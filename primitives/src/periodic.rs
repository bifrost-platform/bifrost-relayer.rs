use alloy::primitives::U256;
use serde::Deserialize;

use crate::{
	constants::schedule::MAX_ROLLBACK_ATTEMPTS, contracts::socket::Socket_Struct::Socket_Message,
};

#[derive(Clone, Debug, Deserialize)]
pub struct PriceResponse {
	/// The current price of the token.
	pub price: U256,
	/// Base currency trade volume in the last 24h.
	pub volume: U256,
}

#[derive(Debug, Clone, Deserialize)]
pub enum PriceSource {
	Binance,
	Bithumb,
	Chainlink,
	Gateio,
	Htx,
	Kucoin,
	Upbit,
	Coinbase,
	ExchangeRate,
}

#[derive(Clone, Debug)]
/// The channel message that contains a rollbackable socket message.
pub struct RollbackableMessage {
	/// The timestamp that this relayer has tried to process the socket event.
	/// If time passed as long as `ROLLBACK_CHECK_MINIMUM_INTERVAL`, this request will be rollbacked.
	pub timeout_started_at: u64,
	/// The rollbackable socket message. This will be either `Inbound::Requested` or `Outbound::Accepted`.
	pub socket_msg: Socket_Message,
	/// Rollback transactions sent for it so far.
	pub attempts: u32,
}

impl RollbackableMessage {
	pub fn new(timestamp: u64, socket_msg: Socket_Message) -> Self {
		Self { timeout_started_at: timestamp, socket_msg, attempts: 0 }
	}

	/// Records a rollback transaction sent at `now`. Its outcome is not observed (the send is
	/// fire-and-forget), so the timer is re-armed for another try in case it failed or was
	/// dropped. Returns `false` once `MAX_ROLLBACK_ATTEMPTS` have been sent: give up.
	pub fn rearm(&mut self, now: u64) -> bool {
		self.attempts += 1;
		self.timeout_started_at = now;
		self.attempts < MAX_ROLLBACK_ATTEMPTS
	}
}

/// The primitive sequence ID of a single socket request.
pub type RawRequestID = u128;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rollbacks_are_retried_until_the_attempts_run_out() {
		let mut msg = RollbackableMessage::new(100, Socket_Message::default());
		// every send but the last re-arms the timer from the time it was sent
		for attempt in 1..MAX_ROLLBACK_ATTEMPTS {
			assert!(msg.rearm(100 + u64::from(attempt)));
			assert_eq!(msg.timeout_started_at, 100 + u64::from(attempt));
		}
		assert!(!msg.rearm(1_000));
		assert_eq!(msg.attempts, MAX_ROLLBACK_ATTEMPTS);
	}
}
