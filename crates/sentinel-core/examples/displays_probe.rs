//! Headless multi-screen check: list the first ready device's screens, mirror all of them at
//! once for a few seconds, and save a screenshot of each to the given folder (default: temp dir).
//! `cargo run -p sentinel-core --example displays_probe -- [out-dir]`
use std::time::{Duration, Instant};

use sentinel_core::{DisplayInfo, Mirror, MirrorConfig, MirrorStatus, adb, list_displays, media};

fn main() -> anyhow::Result<()> {
    let out_dir = std::env::args().nth(1).map(Into::into).unwrap_or_else(std::env::temp_dir);
    let devices = adb::list_devices()?;
    let device = devices.iter().find(|d| d.is_ready()).ok_or_else(|| anyhow::anyhow!("no ready device"))?;

    let t = Instant::now();
    let displays = list_displays(&device.serial)?;
    println!("{} screen(s), listed in {:.2}s:", displays.len(), t.elapsed().as_secs_f32());
    for d in &displays {
        println!("  {:<12} id {} {:?} {}x{} physical {:?}{}", DisplayInfo::label(&displays, d.id), d.id, d.name,
            d.width, d.height, d.physical_id, if d.off { " (off)" } else { "" });
    }

    let mirrors: Vec<Mirror> = displays
        .iter()
        .map(|d| Mirror::start(&device.serial, MirrorConfig { display_id: d.id, ..Default::default() }))
        .collect();
    std::thread::sleep(Duration::from_secs(5));
    for (d, m) in displays.iter().zip(&mirrors) {
        let size = match m.status() {
            MirrorStatus::Streaming { width, height, .. } => format!("{width}x{height}"),
            other => format!("{other:?}"),
        };
        println!("  display {}: {size}, {} frames decoded", d.id, m.frames_decoded());
    }
    drop(mirrors);

    for d in &displays {
        let png = media::screenshot_png(&device.serial, d.physical_id)?;
        let path = out_dir.join(format!("display-{}.png", d.id));
        std::fs::write(&path, &png)?;
        println!("  screenshot of display {} -> {} ({} bytes)", d.id, path.display(), png.len());
    }
    Ok(())
}
