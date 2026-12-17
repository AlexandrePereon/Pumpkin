//! Known packs beyond vanilla's, and the ones a client must hold.
//!
//! In configuration the server lists the data packs it runs that a client may already
//! hold (`ClientboundSelectKnownPacks`); the client answers with those it holds at the
//! same namespace, id **and version** (`ServerboundSelectKnownPacks`, vanilla's
//! `KnownPack` equality). Vanilla uses the answer only to skip sending registry data the
//! client already has.
//!
//! A pack may be declared here by code that runs a mod's server side: it is asked after
//! vanilla's packs, in declaration order. A pack declared as required makes the answer a
//! version check: a client whose answer lacks it does not run that mod at that version
//! (for a mod loader that makes each mod's data a known pack, as Fabric API's resource
//! loader does: `vanilla:<mod id> <mod version>`), and it is disconnected with the
//! packs it lacks. Pumpkin always sends registry data in full, whatever the answer.

use std::sync::{Mutex, PoisonError};

use pumpkin_protocol::KnownPack;
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::NamedColor;

/// A pack the server asks about beyond vanilla's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraKnownPack {
    pub namespace: String,
    pub id: String,
    pub version: String,
    /// The name shown when a client lacks it (a mod's name).
    pub name: String,
    /// Whether a client must hold it to join.
    pub required: bool,
}

impl ExtraKnownPack {
    /// The pack as it goes on the wire.
    #[must_use]
    pub fn as_known_pack(&self) -> KnownPack<'_> {
        KnownPack {
            namespace: &self.namespace,
            id: &self.id,
            version: &self.version,
        }
    }

    fn matches(&self, pack: &KnownPack<'_>) -> bool {
        self.namespace == pack.namespace && self.id == pack.id && self.version == pack.version
    }
}

/// The declared packs, in declaration order.
static EXTRA: Mutex<Vec<ExtraKnownPack>> = Mutex::new(Vec::new());

/// Declares a pack. Call before the server accepts connections. A second declaration of
/// the same namespace and id replaces the first.
pub fn register(pack: ExtraKnownPack) {
    let mut packs = EXTRA.lock().unwrap_or_else(PoisonError::into_inner);
    packs.retain(|p| p.namespace != pack.namespace || p.id != pack.id);
    packs.push(pack);
}

/// The declared packs.
#[must_use]
pub fn extra() -> Vec<ExtraKnownPack> {
    EXTRA.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// `known` followed by the declared packs it does not already hold (by namespace and id).
pub fn append_extra<'a>(known: &mut Vec<KnownPack<'a>>, extra: &'a [ExtraKnownPack]) {
    for pack in extra {
        if !known
            .iter()
            .any(|k| k.namespace == pack.namespace && k.id == pack.id)
        {
            known.push(pack.as_known_pack());
        }
    }
}

/// The required packs, among `declared`, that the client's answer lacks.
#[must_use]
pub fn missing_required<'d>(
    declared: &'d [ExtraKnownPack],
    answer: &[KnownPack<'_>],
) -> Vec<&'d ExtraKnownPack> {
    declared
        .iter()
        .filter(|pack| pack.required && !answer.iter().any(|a| pack.matches(a)))
        .collect()
}

/// A translation with its English text as the fallback, for clients without the key.
fn localized(key: &'static str, fallback: &'static str, with: Vec<TextComponent>) -> TextComponent {
    TextComponent::translate_with_fallback(key, fallback, with)
}

/// Why a client lacking required packs is refused.
///
/// Fabric API's mismatched-versions text (`fabric-mod-protocol-api-v1`, the message a
/// Fabric client shows when mod versions differ), with its English text as fallbacks. One
/// entry per pack (at most 5): the name, the client's side "Missing!" (its answer says
/// only that it lacks this exact version) and the server's version.
#[must_use]
pub fn refusal_message(missing: &[&ExtraKnownPack]) -> TextComponent {
    let mut text = TextComponent::text("")
        .add_child(localized(
            "text.fabric-mod-protocol-v1.mismatched.title",
            "Required mod versions are mismatched!",
            vec![],
        ))
        .add_child(TextComponent::text("\n"))
        .add_child(localized(
            "text.fabric-mod-protocol-v1.mismatched.desc",
            "This usually means mods on your client don't match ones on the server!",
            vec![],
        ))
        .add_child(TextComponent::text("\n\n"))
        .add_child(
            localized(
                "text.fabric-mod-protocol-v1.mismatched.entries.title",
                "== Mismatched entries ==",
                vec![],
            )
            .color_named(NamedColor::Red),
        )
        .add_child(TextComponent::text("\n"));
    let shown = missing.len().min(5);
    for (i, pack) in missing.iter().take(shown).enumerate() {
        let local = localized("text.fabric-mod-protocol-v1.missing", "Missing!", vec![])
            .color_named(NamedColor::DarkRed);
        let remote = TextComponent::text(pack.version.clone()).color_named(NamedColor::Yellow);
        let mut entry = localized(
            "text.fabric-mod-protocol-v1.entry",
            "%s (Local: %s, Remote: %s)",
            vec![
                TextComponent::text(pack.name.clone()).color_named(NamedColor::White),
                local,
                remote,
            ],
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
                localized(
                    "text.fabric-mod-protocol-v1.and_x_more",
                    "...and %s more...",
                    vec![TextComponent::text((missing.len() - shown).to_string())],
                )
                .color_named(NamedColor::Gray)
                .italic(),
            ),
        );
    }
    text.add_child(TextComponent::text("\n\n")).add_child(
        localized(
            "text.fabric-mod-protocol-v1.mismatched.contact",
            "Contact the server's administrator for more information!",
            vec![],
        )
        .color_named(NamedColor::Gold),
    )
}

#[cfg(test)]
mod tests {
    use super::{ExtraKnownPack, append_extra, missing_required, refusal_message};
    use pumpkin_protocol::KnownPack;
    use pumpkin_util::version::JavaMinecraftVersion;

    fn pack(id: &str, version: &str, required: bool) -> ExtraKnownPack {
        ExtraKnownPack {
            namespace: "vanilla".into(),
            id: id.into(),
            version: version.into(),
            name: id.to_uppercase(),
            required,
        }
    }

    #[test]
    fn extra_packs_follow_vanilla_once() {
        let extra = [pack("a", "1", true), pack("b", "2", false)];
        let mut known = vec![
            KnownPack { namespace: "minecraft", id: "core", version: "26.3" },
            KnownPack { namespace: "vanilla", id: "b", version: "2" },
        ];
        append_extra(&mut known, &extra);
        let ids: Vec<_> = known.iter().map(|k| k.id).collect();
        assert_eq!(ids, ["core", "b", "a"]);
    }

    #[test]
    fn a_required_pack_needs_the_same_version() {
        let declared = [pack("a", "1", true), pack("b", "2", false), pack("c", "3", true)];
        let answer = [
            KnownPack { namespace: "minecraft", id: "core", version: "26.3" },
            KnownPack { namespace: "vanilla", id: "a", version: "1" },
            KnownPack { namespace: "vanilla", id: "c", version: "4" },
        ];
        let missing: Vec<_> = missing_required(&declared, &answer).iter().map(|p| p.id.as_str()).collect();
        assert_eq!(missing, ["c"]);
        assert!(missing_required(&declared, &answer[..2]).iter().all(|p| p.id == "c"));
        assert_eq!(missing_required(&declared, &[]).len(), 2);
    }

    #[test]
    fn the_refusal_names_each_pack_and_the_server_version() {
        let declared = [pack("a", "1.2", true)];
        let missing = missing_required(&declared, &[]);
        let json = refusal_message(&missing).to_json_value_for_version(&JavaMinecraftVersion::V_26_3);
        let text = json.to_string();
        assert!(text.contains("text.fabric-mod-protocol-v1.mismatched.title"));
        assert!(text.contains("\"A\""));
        assert!(text.contains("\"1.2\""));
        assert!(text.contains("Required mod versions are mismatched!"));
    }
}
