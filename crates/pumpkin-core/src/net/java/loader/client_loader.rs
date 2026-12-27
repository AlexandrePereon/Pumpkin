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
//! Forge (`MinecraftForge`, milestone 115) is told apart earlier: its client marks the
//! handshake's host name with `\0FORGE` (`NetworkContext.enhanceHostName`), and a Forge
//! server decides at the handshake, before login (`ServerLifecycleHooks.handleServerLogin`).
//! On a server serving Forge, a marked client runs Forge's handshake whatever else is
//! served; an unmarked one is detected as before among the other loaders (no brand wait
//! unless Fabric and `NeoForge` are both served). [`forge_admission`] is the handshake-time
//! check.

use std::sync::OnceLock;
use std::time::Duration;

/// The handshake a connection runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientLoader {
    /// Fabric's: its channel exchange, mod protocol, known packs and registry sync. Vanilla
    /// clients take this path on a server that serves Fabric.
    Fabric,
    /// `NeoForge`'s: its negotiation, frozen registry sync and configuration tasks.
    NeoForge,
    /// Forge's: `forge:handshake`'s mod and channel lists, registry snapshots and config
    /// files. Vanilla clients take this path (vanilla's tasks only) on a server serving
    /// Forge alone.
    Forge,
}

impl ClientLoader {
    /// The name in logs and configuration files.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fabric => "fabric",
            Self::NeoForge => "neoforge",
            Self::Forge => "forge",
        }
    }
}

/// What a server serves, set once at startup.
#[derive(Clone, Debug)]
struct Served {
    fabric: bool,
    neoforge: bool,
    forge: bool,
    /// World packs whose data only one loader's clients are told about (`NeoForge`'s own
    /// pack: its `c:` and `neoforge:` tags).
    packs: Vec<(String, ClientLoader)>,
}

static SERVED: OnceLock<Served> = OnceLock::new();

/// How long a server serving Fabric and `NeoForge` waits for the client's brand after the login
/// acknowledgement before it starts Fabric's handshake (a client that sends none).
pub const BRAND_WAIT: Duration = Duration::from_secs(2);

/// Sets what this server serves. Call once at startup, before connections are accepted.
/// `neoforge` and `forge` must only be `true` once that loader's server data is installed.
/// With neither, Fabric is served.
pub fn set_served(fabric: bool, neoforge: bool, forge: bool, packs: Vec<(String, ClientLoader)>) {
    let fabric = fabric || !(neoforge || forge);
    if SERVED
        .set(Served {
            fabric,
            neoforge,
            forge,
            packs,
        })
        .is_err()
    {
        tracing::warn!("the served loaders were already set");
    }
}

/// (Fabric, `NeoForge`, Forge).
fn served() -> (bool, bool, bool) {
    SERVED
        .get()
        .map_or((true, false, false), |s| (s.fabric, s.neoforge, s.forge))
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

/// Whether Forge clients are served.
#[must_use]
pub fn serves_forge() -> bool {
    served().2
}

/// Whether each connection's loader is detected: more than one loader served, so each
/// loader's clients have a view of their own.
#[must_use]
pub fn detects() -> bool {
    let (fabric, neoforge, forge) = served();
    u8::from(fabric) + u8::from(neoforge) + u8::from(forge) > 1
}

/// Whether the server waits for an unmarked client's brand: Fabric and `NeoForge` both
/// served (a Forge client is known from its host name already).
#[must_use]
pub fn waits_for_brand() -> bool {
    let (fabric, neoforge, _) = served();
    fabric && neoforge
}

/// Whether `NeoForge` is the only loader served: every connection runs its handshake, and
/// the server's own view (tags, display names) is `NeoForge`'s.
#[must_use]
pub fn only_neoforge() -> bool {
    served() == (false, true, false)
}

/// Whether Forge is the only loader served: the server's own view (tags) is Forge's.
#[must_use]
pub fn only_forge() -> bool {
    served() == (false, false, true)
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
/// serving one loader always answers in it; on one serving Forge, a client with Forge's host
/// marker runs Forge's.
#[must_use]
pub fn detect(brand: Option<&str>, host: &str) -> ClientLoader {
    match served() {
        (false, true, false) => ClientLoader::NeoForge,
        (false, false, true) => ClientLoader::Forge,
        (fabric, neoforge, forge) => {
            if forge && super::forge::host_marker(host).is_some() {
                ClientLoader::Forge
            } else if fabric && neoforge {
                from_brand(brand)
            } else if neoforge {
                ClientLoader::NeoForge
            } else {
                ClientLoader::Fabric
            }
        }
    }
}

fn from_brand(brand: Option<&str>) -> ClientLoader {
    match brand {
        Some("neoforge") => ClientLoader::NeoForge,
        _ => ClientLoader::Fabric,
    }
}

/// Forge's check at the handshake (`ServerLifecycleHooks.handleServerLogin`), for a login on
/// a server serving Forge: `Err` with the reason when the connection is refused there. A
/// marked client of another network version is refused; an unmarked one only on a server
/// serving Forge alone, when a channel does not accept vanilla clients (on a server serving
/// other loaders too, it is theirs).
pub fn forge_admission(host: &str) -> Result<(), String> {
    let Some(forge) = super::forge::active().filter(|_| serves_forge()) else {
        return Ok(());
    };
    match super::forge::host_marker(host) {
        Some(version) if version != super::forge::NET_VERSION => Err(format!(
            "This modded server is not impl compatible with your modded client. Please verify your Forge version closely matches the server. Got net version {version} this server is net version {}",
            super::forge::NET_VERSION
        )),
        None if only_forge() && !forge.accepts_vanilla() => Err(
            "This server has mods that require Forge to be installed on the client. Contact your server admin for more details."
                .to_owned(),
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientLoader, from_brand};

    #[test]
    fn brands() {
        assert_eq!(
            from_brand(Some("neoforge")),
            ClientLoader::NeoForge
        );
        assert_eq!(
            from_brand(Some("fabric")),
            ClientLoader::Fabric
        );
        assert_eq!(
            from_brand(Some("vanilla")),
            ClientLoader::Fabric
        );
        assert_eq!(
            from_brand(Some("quilt,fabric")),
            ClientLoader::Fabric
        );
        assert_eq!(from_brand(None), ClientLoader::Fabric);
        // A forged-looking brand is not NeoForge's.
        assert_eq!(
            from_brand(Some("neoforge,fabric")),
            ClientLoader::Fabric
        );
    }
}
