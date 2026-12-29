//! Platform-agnostic out-of-band bootstrap relay interface (#1084).
//!
//! Implementations dial a raw TCP stream to the control-plane host through a
//! cached proxy ingress while bypassing the client's own TUN. The account
//! client still performs full end-to-end TLS and WebPKI certificate
//! verification over the returned stream so relay nodes only ever forward
//! opaque ciphertext.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};

/// Raw bidirectional stream returned by a [`ControlPlaneRelay`].
pub trait RelayStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> RelayStream for T {}

/// Boxed future returned by [`ControlPlaneRelay::dial_tcp`].
pub type RelayFuture<'a> =
    Pin<Box<dyn Future<Output = io::Result<Box<dyn RelayStream>>> + Send + 'a>>;

/// Out-of-band TCP stream dialer used as Level 2 control-plane recovery when
/// direct and DoH/ECH paths are completely blocked.
pub trait ControlPlaneRelay: Send + Sync {
    /// Opens a raw TCP byte stream to `(host, port)` through a cached proxy
    /// ingress without routing through the client's own virtual TUN.
    fn dial_tcp<'a>(&'a self, host: &'a str, port: u16, timeout: Duration) -> RelayFuture<'a>;

    /// Returns `true` when cached proxy ingress candidates are available.
    fn is_available(&self) -> bool {
        true
    }

    /// Notifies the relay that the host's physical network changed so cached
    /// connections or instances bound to a stale interface can be recycled.
    fn notify_network_changed(&self) {}
}
