//! Fabric API's mod protocol (`fabric-mod-protocol-api-v1`, Fabric API 0.169), the server's
//! side.
//!
//! A Fabric mod may declare protocol versions in its `fabric.mod.json`
//! (`fabric:mod_protocol_v1`). The server sends its list to every client that can take it, as
//! a configuration task run before registry sync, and waits for the answer; the client checks
//! the list against its own and disconnects itself on a mismatch. A client that cannot take
//! the list is disconnected by the server when one of the server's protocols requires the
//! client to have it. The server's status answer carries the list too.
//!
//! Reference: Fabric API branch `26.3` (`798eca09`): `ModProtocolManager`, `ModProtocolInit`,
//! `RemoteModProtocol`, the two payloads, `MinecraftServerMixin` / `ServerStatusMixin`.
//! Pumpkin has no mod jars: the protocols are declared by the code that ports a mod
//! ([`register`]), from what its locked jar declares.

use std::sync::{Mutex, PoisonError};

use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::ser::{NetworkWriteExt, WritingError};
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::NamedColor;

/// `ClientboundModProtocolRequestPayload`.
pub const REQUEST_CHANNEL: &str = "fabric:mod_protocol/request/v1";
/// `ServerboundModProtocolResponsePayload`.
pub const RESPONSE_CHANNEL: &str = "fabric:mod_protocol/response/v1";

/// One protocol, as `ModProtocolImpl` holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModProtocol {
    /// `mod:<mod id>` for a protocol a mod declares as a plain requirement string.
    pub id: String,
    /// The mod's name, shown in the mismatch messages.
    pub name: String,
    /// This side's version of the protocol (the mod's version by default).
    pub version: String,
    /// A version predicate the client must meet (empty: none).
    pub require_client: String,
    /// A version predicate the server must meet, checked by the client (empty: none).
    pub require_server: String,
}

impl ModProtocol {
    /// What a mod's `"fabric:mod_protocol_v1": "<requirement>"` declares
    /// (`ModProtocolLocator`): `mod:<id>`, its name and version, the requirement both ways.
    #[must_use]
    pub fn from_requirement(mod_id: &str, name: &str, version: &str, requirement: &str) -> Self {
        Self {
            id: format!("mod:{mod_id}"),
            name: name.to_owned(),
            version: version.to_owned(),
            require_client: requirement.to_owned(),
            require_server: requirement.to_owned(),
        }
    }
}

/// The server's protocols, in registration order (Fabric's `LOCAL_MOD_PROTOCOLS`).
static PROTOCOLS: Mutex<Vec<ModProtocol>> = Mutex::new(Vec::new());

/// Declares a protocol. Call before the server accepts connections. A second protocol of
/// the same id replaces the first (Fabric refuses duplicates at startup).
pub fn register(protocol: ModProtocol) {
    let mut protocols = PROTOCOLS.lock().unwrap_or_else(PoisonError::into_inner);
    protocols.retain(|p| p.id != protocol.id);
    protocols.push(protocol);
}

/// The declared protocols.
#[must_use]
pub fn protocols() -> Vec<ModProtocol> {
    PROTOCOLS.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Whether a protocol requires the client to have it (`REQUIRED_ON_CLIENT` is not empty).
#[must_use]
pub fn required_on_client() -> bool {
    protocols().iter().any(|p| !p.require_client.is_empty())
}

/// The request's body.
///
/// Each protocol as the client gets it (`asClientbound`: id, name, version, the client's
/// requirement), then `disconnect = true` (the client disconnects itself on a mismatch
/// rather than answering with what is missing).
pub fn request_payload(protocols: &[ModProtocol]) -> Result<Vec<u8>, WritingError> {
    let mut out = Vec::new();
    out.write_var_int(&VarInt(i32::try_from(protocols.len()).map_err(|_| WritingError::Message("too many protocols".into()))?))?;
    for protocol in protocols {
        for field in [&protocol.id, &protocol.name, &protocol.version, &protocol.require_client] {
            out.write_string(field)?;
        }
    }
    out.write_bool(true)?;
    Ok(out)
}

/// The status answer's `fabric:mod_protocol/versions/v1` entries (`COMPRESSED_CODEC`):
/// `id NUL version`, then `NUL requirement` if there is one; `None` without protocols.
#[must_use]
pub fn status_entries() -> Option<Vec<String>> {
    let protocols = protocols();
    (!protocols.is_empty()).then(|| {
        protocols
            .iter()
            .map(|p| {
                let mut entry = format!("{}\0{}", p.id, p.version);
                if !p.require_client.is_empty() {
                    entry.push('\0');
                    entry.push_str(&p.require_client);
                }
                entry
            })
            .collect()
    })
}

/// `LocalizedComponents.translatable`: the key, with Fabric API's English text as the
/// fallback (a client without the module has no translation for it).
fn localized(key: &'static str, with: Vec<TextComponent>) -> TextComponent {
    let fallback = match key {
        "text.fabric-mod-protocol-v1.entry" => "%s (Local: %s, Remote: %s)",
        "text.fabric-mod-protocol-v1.fabric_api" => "Fabric API",
        "text.fabric-mod-protocol-v1.loader_and_fabric_api" => "Fabric Loader and Fabric API",
        "text.fabric-mod-protocol-v1.mismatched.contact" => "Contact the server's administrator for more information!",
        "text.fabric-mod-protocol-v1.mismatched.entries.title" => "== Mismatched entries ==",
        "text.fabric-mod-protocol-v1.mismatched.vanilla_client.desc" => "This means you are missing all mods required by this server!",
        "text.fabric-mod-protocol-v1.mismatched.vanilla_client.title" => "This server requires %s to be installed on your client!",
        "text.fabric-mod-protocol-v1.missing" => "Missing!",
        _ => "",
    };
    TextComponent::translate_with_fallback(key, fallback, with)
}

/// `ModProtocolManager.getIncompatibleClientMessage`: why a client that cannot take the
/// protocol list is disconnected, with the protocols it would need.
#[must_use]
pub fn incompatible_client_message(brand: Option<&str>) -> TextComponent {
    let brand_text = match brand {
        Some("fabric") => localized("text.fabric-mod-protocol-v1.fabric_api", vec![]),
        _ => localized("text.fabric-mod-protocol-v1.loader_and_fabric_api", vec![]),
    }
    .color_named(NamedColor::Green);
    let mut text = TextComponent::text("")
        .add_child(localized("text.fabric-mod-protocol-v1.mismatched.vanilla_client.title", vec![brand_text]))
        .add_child(TextComponent::text("\n"))
        .add_child(localized("text.fabric-mod-protocol-v1.mismatched.vanilla_client.desc", vec![]))
        .add_child(TextComponent::text("\n\n"))
        .add_child(localized("text.fabric-mod-protocol-v1.mismatched.entries.title", vec![]).color_named(NamedColor::Red))
        .add_child(TextComponent::text("\n"));
    // `appendComponentEntries`: sorted by the namespace priority, then by id; at most 5.
    let mut missing: Vec<ModProtocol> = protocols().into_iter().filter(|p| !p.require_client.is_empty()).collect();
    let priority = |p: &ModProtocol| {
        let namespace = p.id.split_once(':').map_or("minecraft", |(namespace, _)| namespace);
        ["special", "mod", "feature"].iter().position(|n| *n == namespace).unwrap_or(3)
    };
    missing.sort_by(|a, b| priority(a).cmp(&priority(b)).then_with(|| a.id.cmp(&b.id)));
    let shown = missing.len().min(5);
    for (i, protocol) in missing.iter().take(shown).enumerate() {
        let local = localized("text.fabric-mod-protocol-v1.missing", vec![]).color_named(NamedColor::DarkRed);
        let remote = if protocol.version.is_empty() {
            localized("text.fabric-mod-protocol-v1.missing", vec![]).color_named(NamedColor::DarkRed)
        } else {
            TextComponent::text(protocol.version.clone()).color_named(NamedColor::Yellow)
        };
        let mut entry = localized(
            "text.fabric-mod-protocol-v1.entry",
            vec![TextComponent::text(protocol.name.clone()).color_named(NamedColor::White), local, remote],
        )
        .color_named(NamedColor::Gray);
        if i + 1 < shown {
            entry = entry.add_child(TextComponent::text("\n"));
        }
        text = text.add_child(entry);
    }
    if shown < missing.len() {
        text = text.add_child(
            TextComponent::text("\n").add_child(
                TextComponent::translate_with_fallback(
                    "text.fabric-mod-protocol-v1.and_x_more",
                    "...and %s more...",
                    vec![TextComponent::text((missing.len() - shown).to_string())],
                )
                .color_named(NamedColor::Gray)
                .italic(),
            ),
        );
    }
    text.add_child(TextComponent::text("\n\n"))
        .add_child(localized("text.fabric-mod-protocol-v1.mismatched.contact", vec![]).color_named(NamedColor::Gold))
}

#[cfg(test)]
mod tests {
    use super::{ModProtocol, request_payload};

    /// The request as Fabric API writes it: a list (count, then four strings each), then the
    /// disconnect flag.
    #[test]
    fn request_matches_fabric_wire_format() {
        let protocol = ModProtocol::from_requirement("pumpkinverse_test", "Pumpkin Verse Test Fixture", "0.1.0", "=0.1.0");
        let payload = request_payload(&[protocol]).unwrap_or_default();
        let mut expected = vec![1u8];
        for field in ["mod:pumpkinverse_test", "Pumpkin Verse Test Fixture", "0.1.0", "=0.1.0"] {
            expected.push(u8::try_from(field.len()).unwrap_or_default());
            expected.extend_from_slice(field.as_bytes());
        }
        expected.push(1);
        assert_eq!(payload, expected);
        assert_eq!(request_payload(&[]).unwrap_or_default(), vec![0, 1]);
    }
}
