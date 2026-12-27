//! A device's screens. Most phones have one; dual-screen handhelds like the AYN Thor, foldables
//! with a cover screen, and phones driving an external monitor have more.
//!
//! Listing runs the agent once in `mode=displays`. Each screen can then be mirrored on its own
//! ([`crate::MirrorConfig::display_id`]) and captured with [`crate::media::screenshot_png`].

use anyhow::{Context, Result, bail};

use crate::{adb, agent};

/// `android.view.Display.FLAG_PRIVATE`: only its owner app can show or capture it.
const FLAG_PRIVATE: u32 = 1 << 2;
/// `android.view.Display.STATE_OFF`.
const STATE_OFF: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    /// Logical display id; 0 is the main screen.
    pub id: u32,
    /// The system's name for it, e.g. "Built-in Screen".
    pub name: String,
    /// Size in its current orientation.
    pub width: u32,
    pub height: u32,
    /// SurfaceFlinger's id for a physical screen, which `screencap -d` wants.
    pub physical_id: Option<u64>,
    /// The screen is switched off (it may still be mirrored, but shows nothing).
    pub off: bool,
}

impl DisplayInfo {
    /// A short label like "Screen 2", numbered in the order the device lists its screens.
    pub fn label(displays: &[DisplayInfo], id: u32) -> String {
        if id == 0 {
            return "Main screen".into();
        }
        match displays.iter().position(|d| d.id == id) {
            Some(ix) => format!("Screen {}", ix + 1),
            None => format!("Display {id}"),
        }
    }
}

/// List the screens Sentinel can mirror, main screen first. Blocks for about a second.
pub fn list_displays(serial: &str) -> Result<Vec<DisplayInfo>> {
    agent::push_to(serial, agent::DISPLAYS_DEVICE_PATH)?;
    let cmd = format!(
        "CLASSPATH={path} app_process / {main} mode=displays cleanup={path}",
        path = agent::DISPLAYS_DEVICE_PATH,
        main = agent::MAIN_CLASS,
    );
    let output = adb::command(Some(serial)).args(["shell", &cmd]).output().context("failed to run the agent")?;
    let displays = parse(&String::from_utf8_lossy(&output.stdout));
    if displays.is_empty() {
        bail!("the agent listed no displays: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(displays)
}

/// Parse `DISPLAY | id | name | width | height | flags | state | unique id` lines.
fn parse(out: &str) -> Vec<DisplayInfo> {
    let mut displays: Vec<DisplayInfo> = out
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
            let [_, id, name, width, height, flags, state, unique_id] =
                f.as_slice().try_into().ok().filter(|f: &[&str; 8]| f[0] == "DISPLAY")?;
            let flags: u32 = flags.parse().ok()?;
            if flags & FLAG_PRIVATE != 0 {
                return None;
            }
            Some(DisplayInfo {
                id: id.parse().ok()?,
                name: name.to_string(),
                width: width.parse().ok()?,
                height: height.parse().ok()?,
                physical_id: unique_id.strip_prefix("local:").and_then(|n| n.parse().ok()),
                off: state.parse() == Ok(STATE_OFF),
            })
        })
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();
    displays.sort_by_key(|d| d.id);
    displays
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dual_screen_handheld() {
        // AYN Thor (Android 14), plus a private display an emulator app created.
        let out = "DISPLAY\t4\tScreen-2\t1240\t1080\t139\t2\tlocal:4630946482288158084\r\n\
                   DISPLAY\t0\tBuilt-in Screen\t1920\t1080\t131\t2\tlocal:4630946441858561667\n\
                   DISPLAY\t8\tHiddenDisplay\t1920\t1080\t4\t1\tvirtual:org.azahar_emu.azahar,10118,HiddenDisplay,0\n\
                   [agent] some log line\n";
        let displays = parse(out);
        assert_eq!(
            displays,
            [
                DisplayInfo {
                    id: 0,
                    name: "Built-in Screen".into(),
                    width: 1920,
                    height: 1080,
                    physical_id: Some(4630946441858561667),
                    off: false,
                },
                DisplayInfo {
                    id: 4,
                    name: "Screen-2".into(),
                    width: 1240,
                    height: 1080,
                    physical_id: Some(4630946482288158084),
                    off: false,
                },
            ]
        );
        assert_eq!(DisplayInfo::label(&displays, 0), "Main screen");
        assert_eq!(DisplayInfo::label(&displays, 4), "Screen 2");
    }

    #[test]
    fn virtual_display_has_no_physical_id() {
        let d = parse("DISPLAY\t2\tHDMI\t1920\t1080\t0\t1\tvirtual:com.example,1\n");
        assert_eq!(d[0].physical_id, None);
        assert!(d[0].off);
    }
}
