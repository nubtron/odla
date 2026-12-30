//! A colour for each provider, so that the same model from two providers --
//! Ember from OpenRouter and Ember from OpenCode Go, say -- can be told apart
//! at a glance. The interface asks through [`super::Extension::provider_color`]
//! and [`super::Host::provider_color`]; this extension only says which colour.
//!
//! A provider named in `init.lua` keeps the colour set there, the providers
//! odla knows best are picked by hand, and any other gets one from the palette
//! by its name, stable from one session to the next:
//!
//! ```lua
//! extensions["provider-colors"] = {openrouter = "#a277d6"} -- a colour like "#rrggbb"
//! -- extensions["provider-colors"] = false                  -- plain, as before
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;

use super::{Extension, Loader};
use crate::view::Color;

pub const NAME: &str = "provider-colors";

/// Colours of middle brightness, distinct from each other and readable on a
/// dark and on a light background, as with the model in the status bar.
const PALETTE: [Color; 8] = [
    Color::Rgb(97, 145, 214),  // blue, the model's colour before this extension
    Color::Rgb(225, 130, 55),  // orange
    Color::Rgb(170, 110, 210), // violet
    Color::Rgb(105, 170, 105), // green
    Color::Rgb(215, 95, 115),  // rose
    Color::Rgb(80, 165, 185),  // cyan
    Color::Rgb(200, 160, 60),  // gold
    Color::Rgb(190, 120, 160), // mauve
];

/// Picked by hand, where two are easily confused: the first is Codex's blue.
const KNOWN: [(&str, usize); 4] = [("codex", 0), ("opencode-go", 1), ("openrouter", 2), ("openai", 3)];

#[derive(Default, Deserialize)]
#[serde(default)]
struct Settings {
    /// Provider name to a colour like "#rrggbb".
    #[serde(flatten)]
    colors: BTreeMap<String, String>,
}

/// The colours of the providers, as set; others follow [`ProviderColors::color`].
#[derive(Default)]
pub struct ProviderColors {
    set: BTreeMap<String, Color>,
}

pub fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let settings: Settings = loader.settings()?;
    let mut set = BTreeMap::new();
    for (provider, text) in &settings.colors {
        ensure!(!provider.is_empty(), "extensions[{NAME:?}] has a colour for no provider");
        match hex(text) {
            Some(color) => drop(set.insert(provider.clone(), color)),
            None => bail!("extensions[{NAME:?}].{provider} = {text:?} is not a colour like \"#a277d6\""),
        }
    }
    Ok(Some(Arc::new(ProviderColors { set })))
}

impl ProviderColors {
    /// The colour `provider` is shown in: as set, else one picked by hand for
    /// the best known, else one from the palette by the hash of its name.
    pub fn color(&self, provider: &str) -> Color {
        if let Some(color) = self.set.get(provider) {
            return *color;
        }
        if let Some((_, slot)) = KNOWN.iter().find(|(known, _)| *known == provider) {
            return PALETTE[*slot];
        }
        PALETTE[hash(provider) % PALETTE.len()]
    }
}

/// A stable hash of a name: the same in every process, unlike the default one.
fn hash(name: &str) -> usize {
    name.bytes().fold(0usize, |hash, byte| (hash ^ byte as usize).wrapping_mul(0x0100_0193))
}

/// A colour like `#a277d6`.
pub(crate) fn hex(text: &str) -> Option<Color> {
    let text = text.strip_prefix('#').unwrap_or(text);
    let part = |at: usize| u8::from_str_radix(text.get(at..at + 2)?, 16).ok();
    if text.len() != 6 {
        return None;
    }
    Some(Color::Rgb(part(0)?, part(2)?, part(4)?))
}

#[async_trait]
impl Extension for ProviderColors {
    fn name(&self) -> &'static str {
        NAME
    }

    fn provider_color(&self, provider: &str) -> Option<Color> {
        Some(self.color(provider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::Host;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[test]
    fn the_best_known_providers_have_colours_of_their_own() {
        let colors = ProviderColors::default();
        let known: Vec<_> = KNOWN.iter().map(|(name, _)| colors.color(name)).collect();
        assert_eq!(known, KNOWN.iter().map(|&(_, slot)| PALETTE[slot]).collect::<Vec<_>>());
        // Ember from OpenRouter is not Ember from OpenCode Go.
        assert_ne!(colors.color("openrouter"), colors.color("opencode-go"));
        assert_eq!(colors.color("codex"), Color::Rgb(97, 145, 214));
    }

    #[test]
    fn another_provider_gets_a_palette_colour_by_its_name() {
        let colors = ProviderColors::default();
        for provider in ["gateway", "jev", "someone-else"] {
            assert!(PALETTE.contains(&colors.color(provider)), "{provider}");
            assert_eq!(colors.color(provider), colors.color(provider));
        }
        assert_ne!(hash("gateway"), 0);
    }

    #[test]
    fn a_colour_can_be_set_and_is_checked() {
        assert_eq!(hex("#a277d6"), Some(Color::Rgb(0xa2, 0x77, 0xd6)));
        assert_eq!(hex("e18237"), Some(Color::Rgb(0xe1, 0x82, 0x37)));
        for bad in ["", "#12345", "#1234567", "#gggggg", "red"] {
            assert_eq!(hex(bad), None, "{bad:?}");
        }
        let colors = ProviderColors { set: BTreeMap::from([("openrouter".into(), hex("#a277d6").unwrap())]) };
        assert_eq!(colors.color("openrouter"), Color::Rgb(0xa2, 0x77, 0xd6));
        assert_ne!(colors.color("openrouter"), ProviderColors::default().color("openrouter"));
    }

    #[test]
    fn the_host_asks_the_extension() {
        let host = Host::new(|_| None);
        let colors: Arc<dyn Extension> = Arc::new(ProviderColors::default());
        let _hooks = super::super::Hooks::new(&[colors], &host, mpsc::unbounded_channel().0);
        assert_eq!(host.provider_color("openrouter"), Some(PALETTE[2]));
        assert_ne!(host.provider_color("openrouter"), host.provider_color("opencode-go"));
        assert!(Host::new(|_| None).provider_color("openrouter").is_none());
    }
}
