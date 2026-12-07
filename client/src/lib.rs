#![warn(unused_crate_dependencies)]

pub mod btc;
pub mod eth;
pub mod failover;
pub mod sol;
pub mod substrate;

use br_primitives::constants::tx::{DEFAULT_CALL_RETRIES, DEFAULT_CALL_RETRY_INTERVAL_MS};
use std::{future::Future, time::Duration};

/// `retry` with the default call retry budget, for one event or log a handler would otherwise
/// lose (or abort its whole batch on) after a single failure.
pub async fn retry_default<T, Fut>(op: impl FnMut() -> Fut) -> eyre::Result<T>
where
	Fut: Future<Output = eyre::Result<T>>,
{
	retry(DEFAULT_CALL_RETRIES, Duration::from_millis(DEFAULT_CALL_RETRY_INTERVAL_MS), op).await
}

/// Runs `op` up to `attempts` times, `interval` apart, and returns its first success or its
/// last error. For work a caller would otherwise drop, or abort on, after a single failure
/// (the RPC transport has already retried each call by then).
pub async fn retry<T, Fut>(
	attempts: u32,
	interval: Duration,
	mut op: impl FnMut() -> Fut,
) -> eyre::Result<T>
where
	Fut: Future<Output = eyre::Result<T>>,
{
	let mut attempt = 1;
	loop {
		match op().await {
			Err(_) if attempt < attempts => {
				attempt += 1;
				tokio::time::sleep(interval).await;
			},
			result => return result,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::cell::Cell;

	/// Runs `retry` over an op failing its first `failures` calls; returns the result and how
	/// many calls were made.
	async fn run(failures: u32, attempts: u32) -> (eyre::Result<u32>, u32) {
		let calls = Cell::new(0);
		let result = retry(attempts, Duration::ZERO, || {
			calls.set(calls.get() + 1);
			let call = calls.get();
			std::future::ready(if call > failures { Ok(call) } else { Err(eyre::eyre!("down")) })
		})
		.await;
		(result, calls.get())
	}

	#[tokio::test]
	async fn retries_until_success_or_the_attempts_run_out() {
		// a transient failure is absorbed
		let (result, calls) = run(2, 3).await;
		assert_eq!((result.unwrap(), calls), (3, 3));
		// a lasting one is returned after exactly `attempts` calls
		let (result, calls) = run(u32::MAX, 3).await;
		assert!(result.is_err());
		assert_eq!(calls, 3);
		// success on the first call makes no further call
		assert_eq!(run(0, 3).await.1, 1);
	}
}
