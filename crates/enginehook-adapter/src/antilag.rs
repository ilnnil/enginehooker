//! Seam `policy/anti-lag`: AMD Anti-Lag 2, behind the optional `anti_lag`
//! settings key (off by default, next launch). With the key on the driver is
//! asked for it when the device is made, and `frame/start` gives it its delay
//! before each game tick. With the key off no driver call is made. A card or driver without it is no fault: the game
//! runs without, and the log and the menu say why.

/// Seam of Anti-Lag 2.
pub const SEAM: &str = "policy/anti-lag";

/// AMD's and NVIDIA's PCI vendor ids.
const AMD: u32 = 0x1002;
const NVIDIA: u32 = 0x10DE;
/// The menu's reasons, on the row that is then closed.
const OTHER_CARD: &str = "Only with an AMD graphics card";
const NO_DRIVER: &str = "This graphics driver has no Anti-Lag 2";
const REFLEX_OTHER_CARD: &str = "Only with an NVIDIA graphics card";
const REFLEX_NO_DRIVER: &str = "This graphics driver has no NVIDIA Reflex";

/// Turns AMD Anti-Lag 2 on for AMD cards (if asked) and direct NVAPI NVIDIA
/// Reflex on for NVIDIA cards according to the `reflex` setting.
pub fn start(open: &enginehook_d3d12::device::DeviceOpen) {
    let settings = enginehook_settings::hub::settings();
    if open.adapter().vendor == NVIDIA {
        let mode = match settings.reflex {
            enginehook_settings::model::ReflexMode::Off => enginehook_d3d12::reflex::Mode::Off,
            enginehook_settings::model::ReflexMode::On => enginehook_d3d12::reflex::Mode::On,
            enginehook_settings::model::ReflexMode::Boost => enginehook_d3d12::reflex::Mode::Boost,
        };
        enginehook_d3d12::reflex::set_mode(mode);
        let fg_apart = enginehook_d3d12::framegen::on();
        if let Err(reason) = enginehook_d3d12::reflex::enable(open.device(), fg_apart) {
            enginehook_settings::model::set_no_reflex(REFLEX_NO_DRIVER);
            tracing::warn!(reason, "reflex: direct NVAPI Reflex unavailable; running without it");
        }
        enginehook_settings::model::set_no_anti_lag(OTHER_CARD);
        return;
    }
    enginehook_settings::model::set_no_reflex(REFLEX_OTHER_CARD);
    let asked = settings.anti_lag;
    let why = if open.adapter().vendor != AMD {
        Some(("anti-lag-other-card", OTHER_CARD))
    } else if asked {
        enginehook_d3d12::antilag::enable(open.device()).err().map(|name| (name, NO_DRIVER))
    } else {
        None
    };
    let Some((name, text)) = why else { return };
    enginehook_settings::model::set_no_anti_lag(text);
    if asked {
        tracing::warn!(reason = name, "anti-lag: asked for, not available; the game runs without it");
    }
}
