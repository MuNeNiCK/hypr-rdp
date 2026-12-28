//! Live client drive redirection, independent of clipboard file transfer.

use std::path::PathBuf;
use std::str::FromStr;

use ironrdp_server::{RdpdrServerFactory, SoundServerFactory};

#[cfg(feature = "drive-redirection")]
mod filesystem;
#[cfg(feature = "drive-redirection")]
mod mount;
#[cfg(feature = "drive-redirection")]
mod transport;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriveMode {
    Off,
    ReadOnly,
    ReadWrite,
}

impl FromStr for DriveMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "read-only" => Ok(Self::ReadOnly),
            "read-write" => Ok(Self::ReadWrite),
            _ => anyhow::bail!(
                "invalid drive-mode {value:?}: expected off, read-only, or read-write"
            ),
        }
    }
}

impl DriveMode {
    #[cfg(feature = "drive-redirection")]
    pub(crate) fn permits_write(self) -> bool {
        self == Self::ReadWrite
    }
}

pub(crate) fn factory(
    mode: DriveMode,
    mount_root: Option<PathBuf>,
) -> anyhow::Result<Option<Box<dyn RdpdrServerFactory>>> {
    if mode == DriveMode::Off {
        return Ok(None);
    }
    #[cfg(feature = "drive-redirection")]
    {
        use anyhow::Context as _;
        let root = mount_root
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join("RDP-Drives")))
            .context("drive-mount-dir is required when HOME is unset")?;
        Ok(Some(Box::new(transport::HyprRdpdrFactory::new(
            mode, root,
        )?)))
    }
    #[cfg(not(feature = "drive-redirection"))]
    {
        drop(mount_root);
        anyhow::bail!(
            "drive redirection is not compiled in; rebuild with --features drive-redirection"
        )
    }
}

/// Windows clients require RDPSND to be joined for RDPDR. Offer a valid channel
/// even with audio off, but decline format negotiation so no capture or routing
/// worker starts merely to enable redirected drives.
pub(crate) fn compatibility_sound_factory(mode: DriveMode) -> Option<Box<dyn SoundServerFactory>> {
    #[cfg(feature = "drive-redirection")]
    if mode != DriveMode::Off {
        return Some(Box::new(crate::audio::HyprSoundFactory::new(
            crate::audio::AudioMode::Off,
        )));
    }
    let _ = mode;
    None
}
