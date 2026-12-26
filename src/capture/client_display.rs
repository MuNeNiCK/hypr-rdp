//! Opt-in client geometry for existing headless outputs. Never infer the backend
//! from an output name: a user can name a DRM or nested output anything.
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

pub(super) fn selected_monitor<'a>(monitors: &'a Value, name: &str) -> Result<&'a Value> {
    monitors
        .as_array()
        .context("expected monitors array")?
        .iter()
        .find(|monitor| monitor["name"].as_str() == Some(name))
        .with_context(|| format!("output '{name}' not found"))
}

pub(super) fn require_headless(monitor: &Value) -> Result<()> {
    if !monitor["hardwareDetails"]["backend"]
        .as_str()
        .is_some_and(|backend| backend.eq_ignore_ascii_case("headless"))
    {
        bail!("--follow-client-display requires a confirmed HEADLESS backend; DRM, nested and unknown backends are not allowed");
    }
    if monitor["transform"].as_u64() != Some(0) {
        bail!("--follow-client-display requires an untransformed headless output");
    }
    Ok(())
}

pub(super) fn monitor_scale(monitor: &Value) -> Result<f64> {
    let scale = monitor["scale"]
        .as_f64()
        .context("output scale is missing")?;
    if !scale.is_finite() || scale <= 0.0 {
        bail!("invalid output scale");
    }
    Ok(scale)
}

/// Hyprland 0.57.2 Monitor.cpp searches at most 89 steps on the 1/120
/// fractional-scale grid, higher first on a tie, for integer logical dimensions.
/// Pre-normalize by the same rule, avoiding its warning/default-scale fallback.
/// Pixel dimensions are never rounded to achieve a requested DPI.
pub(super) fn normalize_scale(width: u32, height: u32, requested: f64) -> Result<f64> {
    if width == 0 || height == 0 || !requested.is_finite() || requested <= 0.0 {
        bail!("invalid client output geometry");
    }
    let valid = |scale: f64| {
        scale.is_finite() && scale > 0.0 && {
            let x = f64::from(width) / scale;
            let y = f64::from(height) / scale;
            x == x.round() && y == y.round()
        }
    };
    if valid(requested) {
        return Ok(requested);
    }
    let center = (requested * 120.0).round();
    for distance in 0..90 {
        for step in [center + f64::from(distance), center - f64::from(distance)] {
            let candidate = step / 120.0;
            if valid(candidate) {
                return Ok(candidate);
            }
        }
    }
    bail!("no valid fractional scale within 89/120 of requested scale {requested}")
}

fn monitor_rule(
    monitor: &Value,
    name: &str,
    width: u32,
    height: u32,
    scale: f64,
) -> Result<String> {
    require_headless(monitor)?;
    let x = monitor["x"]
        .as_i64()
        .context("output x position is missing")?;
    let y = monitor["y"]
        .as_i64()
        .context("output y position is missing")?;
    Ok(format!("{name},{width}x{height}@60,{x}x{y},{scale}"))
}

fn geometry_confirmed(monitor: &Value, width: u32, height: u32, scale: f64) -> bool {
    require_headless(monitor).is_ok()
        && monitor["width"].as_u64() == Some(u64::from(width))
        && monitor["height"].as_u64() == Some(u64::from(height))
        && monitor_scale(monitor).is_ok_and(|actual| (actual - scale).abs() < 0.00001)
}

pub(super) fn resize_output(name: &str, width: u32, height: u32, scale: f64) -> Result<()> {
    resize_with_position_policy(name, width, height, scale, true)
}

pub(super) fn resize_managed_output(name: &str, width: u32, height: u32, scale: f64) -> Result<()> {
    resize_with_position_policy(name, width, height, scale, false)
}

fn resize_with_position_policy(
    name: &str,
    width: u32,
    height: u32,
    scale: f64,
    preserve_position: bool,
) -> Result<()> {
    let monitors = crate::hyprland::monitors()?;
    let monitor = selected_monitor(&monitors, name)?;
    require_headless(monitor)?;
    let rule = if preserve_position {
        monitor_rule(monitor, name, width, height, scale)?
    } else {
        super::wayland::headless_monitor_rule(name, &format!("{width}x{height}@60"), scale)
    };
    crate::hyprland::keyword_monitor(&rule).context("failed to apply client headless geometry")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let monitors = crate::hyprland::monitors()?;
        let monitor = selected_monitor(&monitors, name)?;
        require_headless(monitor)?;
        if geometry_confirmed(monitor, width, height, scale) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("headless output '{name}' did not confirm {width}x{height} at scale {scale}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn headless() -> Value {
        json!({"name":"native-rdp", "width":2560, "height":1600,
            "x":5504, "y":0, "scale":1.0, "transform":0,
            "hardwareDetails":{"backend":"HEADLESS"}})
    }

    #[test]
    fn headless_opt_in_rejects_physical_nested_and_unknown_backends() {
        for backend in ["DRM", "WAYLAND", "X11", "", "unknown"] {
            let mut monitor = headless();
            monitor["hardwareDetails"]["backend"] = json!(backend);
            assert!(monitor_rule(&monitor, "native-rdp", 2560, 1600, 1.0).is_err());
        }
        let mut monitor = headless();
        monitor.as_object_mut().unwrap().remove("hardwareDetails");
        assert!(require_headless(&monitor).is_err());
    }

    #[test]
    fn windows_175_percent_keeps_pixels_and_uses_nearest_valid_fractional_scale() {
        let scale = normalize_scale(2560, 1600, 1.75).unwrap();
        assert_eq!(scale, 5.0 / 3.0);
        assert_eq!(2560.0 / scale, 1536.0);
        assert_eq!(1600.0 / scale, 960.0);
        assert_eq!(normalize_scale(2560, 1600, scale).unwrap(), scale);
        assert_eq!(normalize_scale(2560, 1440, 1.25).unwrap(), 1.25);
    }

    #[test]
    fn geometry_confirmation_rejects_stale_scale_size_and_backend() {
        let mut monitor = headless();
        assert!(!geometry_confirmed(&monitor, 2560, 1600, 2.0));
        monitor["scale"] = json!(2.0);
        assert!(geometry_confirmed(&monitor, 2560, 1600, 2.0));
        assert!(!geometry_confirmed(&monitor, 1920, 1080, 2.0));
        monitor["hardwareDetails"]["backend"] = json!("DRM");
        assert!(!geometry_confirmed(&monitor, 2560, 1600, 2.0));
    }
}
