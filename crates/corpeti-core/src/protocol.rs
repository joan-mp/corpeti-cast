use crate::{CastDevice, CastProtocol};
use anyhow::Result;
use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Modular discovery provider trait — allows Miracast P2P, Miracast MICE,
/// and future AirPlay / Chromecast discovery providers to plug in seamlessly.
pub trait DiscoveryProvider: Send + Sync {
    fn protocol(&self) -> CastProtocol;
    fn name(&self) -> &'static str;
    fn scan(&self, duration_secs: u64) -> BoxFuture<'_, Result<Vec<CastDevice>>>;
}
