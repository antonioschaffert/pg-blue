//! The pg-blue accent: blue gradients for chrome (tab bar, toolbar, active
//! tab, primary button). Tuned separately for dark and light themes.

use gpui_kit::{Background, Hsla, linear_color_stop, linear_gradient, rgb};

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

fn pick(dark: bool, d: u32, l: u32) -> Hsla {
    c(if dark { d } else { l })
}

/// Deep navy wash behind the tab bar, darkest on the left.
pub fn tab_bar(dark: bool) -> Background {
    linear_gradient(
        90.,
        linear_color_stop(pick(dark, 0x0b1a33, 0xe6efff), 0.),
        linear_color_stop(pick(dark, 0x10284d, 0xd6e6ff), 1.),
    )
}

/// The active tab: brighter blue at the top fading down into the editor.
pub fn active_tab(dark: bool) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(pick(dark, 0x1d4ed8, 0xbfd7ff).opacity(if dark { 0.55 } else { 0.9 }), 0.),
        linear_color_stop(pick(dark, 0x0f172a, 0xffffff), 1.),
    )
}

/// Thin underline on the active tab.
pub fn active_tab_line(dark: bool) -> Background {
    linear_gradient(
        90.,
        linear_color_stop(pick(dark, 0x38bdf8, 0x0ea5e9), 0.),
        linear_color_stop(pick(dark, 0x6366f1, 0x4f46e5), 1.),
    )
}

/// Query toolbar: a faint blue glow on the left fading to transparent.
pub fn toolbar(dark: bool) -> Background {
    linear_gradient(
        90.,
        linear_color_stop(pick(dark, 0x13306b, 0xdbe8ff).opacity(if dark { 0.55 } else { 0.8 }), 0.),
        linear_color_stop(pick(dark, 0x0b1220, 0xffffff).opacity(0.), 0.75),
    )
}

/// Primary button fill (Run).
pub fn primary_button(hover: bool) -> Background {
    if hover {
        linear_gradient(135., linear_color_stop(c(0x60a5fa), 0.), linear_color_stop(c(0x4f46e5), 1.))
    } else {
        linear_gradient(135., linear_color_stop(c(0x3b82f6), 0.), linear_color_stop(c(0x4338ca), 1.))
    }
}

pub fn primary_border() -> Hsla {
    c(0x93c5fd).opacity(0.35)
}

/// Header strip of side panes ("TABLES IN QUERY").
pub fn pane_header(dark: bool) -> Background {
    linear_gradient(
        90.,
        linear_color_stop(pick(dark, 0x10284d, 0xe6efff), 0.),
        linear_color_stop(pick(dark, 0x0b1220, 0xffffff).opacity(0.), 1.),
    )
}

/// Full-window backdrop for the connect screen: a navy glow from the top-left.
pub fn backdrop(dark: bool) -> Background {
    linear_gradient(
        135.,
        linear_color_stop(pick(dark, 0x0f2a5c, 0xdce9ff), 0.),
        linear_color_stop(pick(dark, 0x0a0a0a, 0xffffff), 0.65),
    )
}

/// The card holding the saved list and form.
pub fn card(dark: bool) -> Background {
    linear_gradient(
        160.,
        linear_color_stop(pick(dark, 0x111c33, 0xf5f9ff), 0.),
        linear_color_stop(pick(dark, 0x0c0f17, 0xffffff), 1.),
    )
}

pub fn card_border(dark: bool) -> Hsla {
    pick(dark, 0x3b82f6, 0x93c5fd).opacity(if dark { 0.28 } else { 0.6 })
}

/// Vertical divider: bright blue at the top, fading toward the bottom.
pub fn divider() -> Background {
    linear_gradient(
        180.,
        linear_color_stop(c(0x3b82f6).opacity(0.55), 0.),
        linear_color_stop(c(0x6366f1).opacity(0.05), 1.),
    )
}

/// The "blue" in the pg-blue wordmark.
pub fn brand() -> Hsla {
    c(0x60a5fa)
}

/// Hover tint for list rows.
pub fn row_hover(dark: bool) -> Hsla {
    pick(dark, 0x1d4ed8, 0xbfdbfe).opacity(if dark { 0.22 } else { 0.6 })
}

/// Environment tag guessed from a connection name, for telling windows apart.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Env {
    Dev,
    Qa,
    Staging,
    Prod,
}

impl Env {
    pub fn from_name(name: &str) -> Option<Env> {
        let words: Vec<String> = name
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .map(str::to_string)
            .collect();
        let has = |ws: &[&str]| words.iter().any(|w| ws.contains(&w.as_str()));
        if has(&["prod", "production", "live"]) {
            Some(Env::Prod)
        } else if has(&["staging", "stage", "stg"]) {
            Some(Env::Staging)
        } else if has(&["qa", "test", "uat"]) {
            Some(Env::Qa)
        } else if has(&["dev", "development", "local"]) {
            Some(Env::Dev)
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Env::Dev => "DEV",
            Env::Qa => "QA",
            Env::Staging => "STAGING",
            Env::Prod => "PROD",
        }
    }

    /// Badge color: blue for dev, violet for QA, amber for staging, red for prod.
    pub fn color(self) -> Hsla {
        c(match self {
            Env::Dev => 0x3b82f6,
            Env::Qa => 0xa855f7,
            Env::Staging => 0xf59e0b,
            Env::Prod => 0xef4444,
        })
    }
}

/// A connection's badge: short label + color.
#[derive(Clone, Debug, PartialEq)]
pub struct Badge {
    pub label: String,
    pub color: Hsla,
}

/// Custom swatches offered by the picker, besides the four environments.
pub const CUSTOM_COLORS: &[(&str, u32)] = &[("Teal", 0x14b8a6), ("Pink", 0xec4899), ("Green", 0x22c55e), ("Slate", 0x64748b)];

/// Resolves a connection's `env` setting into a badge.
/// `""`/`"auto"` guess from the name; `"none"` hides it; `"dev"|"qa"|...` force
/// an environment; `"#rrggbb"` is a custom color labelled with the name's initials.
pub fn badge_for(env: &str, name: &str) -> Option<Badge> {
    let from_env = |e: Env| Badge { label: e.label().into(), color: e.color() };
    match env.trim().to_lowercase().as_str() {
        "" | "auto" => Env::from_name(name).map(from_env),
        "none" => None,
        "dev" => Some(from_env(Env::Dev)),
        "qa" => Some(from_env(Env::Qa)),
        "staging" => Some(from_env(Env::Staging)),
        "prod" => Some(from_env(Env::Prod)),
        hex if hex.starts_with('#') => {
            let rgb = u32::from_str_radix(hex.trim_start_matches('#'), 16).ok()?;
            let label = Env::from_name(name).map(|e| e.label().to_string()).unwrap_or_else(|| initials(name));
            Some(Badge { label, color: c(rgb) })
        }
        _ => Env::from_name(name).map(from_env),
    }
}

/// Up to two capital initials: "Billing replica" -> "BR".
fn initials(name: &str) -> String {
    let s: String = name
        .split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if s.is_empty() { "DB".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::{Env, badge_for};

    #[test]
    fn badges() {
        assert_eq!(badge_for("", "Shop QA").unwrap().label, "QA");
        assert_eq!(badge_for("prod", "Shop QA").unwrap().label, "PROD");
        assert!(badge_for("none", "Shop QA").is_none());
        assert_eq!(badge_for("#ec4899", "Billing replica").unwrap().label, "BR");
        assert_eq!(badge_for("#ec4899", "Billing dev").unwrap().label, "DEV");
    }

    #[test]
    fn env_from_name() {
        assert_eq!(Env::from_name("Shop dev"), Some(Env::Dev));
        assert_eq!(Env::from_name("shop-qa"), Some(Env::Qa));
        assert_eq!(Env::from_name("Billing PROD"), Some(Env::Prod));
        assert_eq!(Env::from_name("Sample shop (local)"), Some(Env::Dev));
        assert_eq!(Env::from_name("product catalog"), None);
    }
}

/// The pg-blue logo (neon golden retriever), embedded in the binary. A 256px
/// PNG rendition of assets/logo.jpg keeps the binary small.
pub fn logo() -> std::sync::Arc<gpui_kit::Image> {
    static LOGO: std::sync::LazyLock<std::sync::Arc<gpui_kit::Image>> = std::sync::LazyLock::new(|| {
        std::sync::Arc::new(gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Png,
            include_bytes!("../assets/logo-256.png").to_vec(),
        ))
    });
    LOGO.clone()
}
