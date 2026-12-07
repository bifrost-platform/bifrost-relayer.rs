pub mod block;
pub mod failover;
pub mod handlers;
pub mod storage;

use br_primitives::constants::btc::MEMPOOL_SPACE_REQUEST_TIMEOUT;
use std::time::Duration;

pub const LOG_TARGET: &str = "bitcoin";

/// The HTTP client for Mempool.space, with a timeout on the whole request (body included).
fn mempool_space_client() -> reqwest::Client {
	reqwest::Client::builder()
		.timeout(Duration::from_secs(MEMPOOL_SPACE_REQUEST_TIMEOUT))
		.build()
		.expect("Failed to build HTTP client")
}
