//! Which loaders this server serves, and which one a connection speaks (milestone 111).
//!
//! A server serves Fabric clients, `NeoForge` clients, or both at once. With one loader,
//! every connection runs that loader's handshake right after the login acknowledgement (a
//! vanilla client goes through it too, as on that loader's server). With both, the server
//! waits for the client's first configuration packet: vanilla's client sends its brand
//! there, before it has read anything from the server (`ClientHandshakePacketListenerImpl.
//! handleLoginFinished`: `LoginAcknowledged`, then `BrandPayload(ClientBrandRetriever.
//! getClientModName())`, then `ClientInformation`). `NeoForge` patches the brand to
//! `neoforge` (`BrandingControl.getClientBranding`); Fabric Loader to `fabric` (a vanilla
//! brand) or `<brand>,fabric`. A `neoforge` brand starts `NeoForge`'s handshake; any other
//! brand, no brand at all, or another packet first starts Fabric's, which also serves
//! vanilla clients (its channel exchange tells them apart).
//!
//! Room for Forge (`MinecraftForge`, not built): its client marks the handshake's host name
//! with `\0FORGE` (`NetworkContext.enhanceHostName`) and runs login-phase checks, so its
//! detection is the host name, before the login ends; [`detect`] already takes it.

use std::sync::OnceLock;
use std::time::Duration;

/// The handshake a connection runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientLoader {
    /// Fabric's: its channel exchange, mod protocol, known packs and registry sync. Vanilla
    /// clients take this path on a server that serves Fabric.
    Fabric,
    /// `NeoForge`'s: its negotiation, frozen registry sync and configuration tasks.
    NeoForge,
}

impl ClientLoader {
    /// The name in logs and configuration files.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fabric => "fabric",
            Self::NeoForge => "neoforge",
        }
    }
}

/// What a server serves, set once at startup.
#[derive(Clone, Debug)]
struct Served {
    fabric: bool,
    neoforge: bool,
    /// World packs whose data only one loader's clients are told about (`NeoForge`'s own
    /// pack: its `c:` and `neoforge:` tags).
    packs: Vec<(String, ClientLoader)>,
}

static SERVED: OnceLock<Served> = OnceLock::new();

/// How long a server serving both loaders waits for the client's brand after the login
/// acknowledgement before it starts Fabric's handshake (a client that sends none).
pub const BRAND_WAIT: Duration = Duration::from_secs(2);

/// Sets what this server serves. Call once at startup, before connections are accepted.
/// `neoforge` must only be `true` once `NeoForge`'s server data is installed.
pub fn set_served(fabric: bool, neoforge: bool, packs: Vec<(String, ClientLoader)>) {
    let fabric = fabric || !neoforge;
    if SERVED
        .set(Served {
            fabric,
            neoforge,
            packs,
        })
        .is_err()
    {
        tracing::warn!("the served loaders were already set");
    }
}

fn served() -> (bool, bool) {
    SERVED
        .get()
        .map_or((true, false), |s| (s.fabric, s.neoforge))
}

/// Whether Fabric clients are served (the default).
#[must_use]
pub fn serves_fabric() -> bool {
    served().0
}

/// Whether `NeoForge` clients are served.
#[must_use]
pub fn serves_neoforge() -> bool {
    served().1
}

/// Whether each connection's loader is detected (both loaders served).
#[must_use]
pub fn detects() -> bool {
    served() == (true, true)
}

/// Whether `NeoForge` is the only loader served: every connection runs its handshake, and
/// the server's own view (tags, display names) is `NeoForge`'s.
#[must_use]
pub fn only_neoforge() -> bool {
    served() == (false, true)
}

/// The loader whose clients alone see the world pack `pack` (by its folder name), if any.
#[must_use]
pub fn pack_loader(pack: &str) -> Option<ClientLoader> {
    let name = pack
        .strip_prefix("file/")
        .or_else(|| pack.strip_prefix("minecraft:"))
        .unwrap_or(pack);
    SERVED
        .get()?
        .packs
        .iter()
        .find_map(|(p, loader)| (p == name).then_some(*loader))
}

/// The handshake for a connection, from what it sent before the server's first packet.
///
/// That is its brand (`None` when it sent none) and the handshake's host name. A server
/// serving one loader always answers in it.
#[must_use]
pub fn detect(brand: Option<&str>, host: &str) -> ClientLoader {
    match served() {
        (false, true) => ClientLoader::NeoForge,
        (true, true) => from_brand(brand, host),
        _ => ClientLoader::Fabric,
    }
}

fn from_brand(brand: Option<&str>, _host: &str) -> ClientLoader {
    // Forge's `\0FORGE` host marker would be read from `_host` here (not served yet).
    match brand {
        Some("neoforge") => ClientLoader::NeoForge,
        _ => ClientLoader::Fabric,
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientLoader, from_brand};

    #[test]
    fn brands() {
        assert_eq!(
            from_brand(Some("neoforge"), "localhost"),
            ClientLoader::NeoForge
        );
        assert_eq!(
            from_brand(Some("fabric"), "localhost"),
            ClientLoader::Fabric
        );
        assert_eq!(
            from_brand(Some("vanilla"), "localhost"),
            ClientLoader::Fabric
        );
        assert_eq!(
            from_brand(Some("quilt,fabric"), "localhost"),
            ClientLoader::Fabric
        );
        assert_eq!(from_brand(None, "localhost"), ClientLoader::Fabric);
        // A forged-looking brand is not NeoForge's.
        assert_eq!(
            from_brand(Some("neoforge,fabric"), "localhost"),
            ClientLoader::Fabric
        );
    }
}
