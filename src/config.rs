//! Settings saved in %APPDATA%\ConsoleCast\config.json.

use crate::chiaki::Pairing;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Quality {
    #[default]
    P1080_60,
    P1080_30,
    P720_60,
}

impl Quality {
    pub const ALL: [Quality; 3] = [Quality::P1080_60, Quality::P1080_30, Quality::P720_60];

    pub fn label(self) -> &'static str {
        match self {
            Quality::P1080_60 => "1080p60",
            Quality::P1080_30 => "1080p30",
            Quality::P720_60 => "720p60",
        }
    }
    pub fn size(self) -> (u32, u32) {
        match self {
            Quality::P720_60 => (1280, 720),
            _ => (1920, 1080),
        }
    }
    pub fn fps(self) -> u32 {
        match self {
            Quality::P1080_30 => 30,
            _ => 60,
        }
    }
    /// What we ask the PS5 to send over the home network.
    pub fn ps5_bitrate_kbps(self) -> u32 {
        match self {
            Quality::P720_60 => 10_000,
            _ => 15_000,
        }
    }
    /// Remote Play settings to fall back to when the PS5's connection is
    /// weak: (width, height, fps, kbps), best first. Level 0 is the chosen
    /// quality; each next level sends less data over the home network.
    pub fn ps5_levels(self) -> &'static [(u32, u32, u32, u32)] {
        match self {
            Quality::P1080_60 => &[(1920, 1080, 60, 15_000), (1920, 1080, 60, 10_000), (1280, 720, 60, 6_000), (1280, 720, 30, 4_000)],
            Quality::P1080_30 => &[(1920, 1080, 30, 15_000), (1920, 1080, 30, 8_000), (1280, 720, 30, 4_000)],
            Quality::P720_60 => &[(1280, 720, 60, 10_000), (1280, 720, 60, 6_000), (1280, 720, 30, 4_000)],
        }
    }
    /// What we send to Facebook (their recommended range for each size).
    pub fn upload_bitrate_kbps(self) -> u32 {
        match self {
            Quality::P1080_60 => 8_000,
            Quality::P1080_30 => 6_000,
            Quality::P720_60 => 4_500,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedPairing {
    pub regist_key: String,
    pub rp_key: String,
    pub nickname: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ps5_ip: String,
    /// Base64 of the 8-byte PSN account id (same format chiaki-ng uses).
    pub psn_account_id: String,
    pub pairing: Option<SavedPairing>,
    pub stream_key: String,
    pub quality: Quality,
    /// Optional full path to ffmpeg.exe; empty = next to the app, then PATH.
    pub ffmpeg_path: String,
}

/// The app was called LiveBridge before. Copies its settings (PS5 pairing,
/// account ID, stream key) to the ConsoleCast folder once, so nobody has to
/// pair again after the rename. The old folder is left untouched.
pub fn migrate_from_livebridge() {
    let Some(base) = dirs::config_dir() else { return };
    let old = base.join("LiveBridge").join("config.json");
    let new = Config::path();
    if !new.exists() && old.exists() {
        if let Some(dir) = new.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::copy(&old, &new);
    }
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ConsoleCast")
            .join("config.json")
    }

    pub fn load() -> Config {
        std::fs::read_to_string(Self::path())
            .ok()
            // Tolerate a UTF-8 BOM (Notepad / PowerShell add one when hand-editing).
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    /// Writes to a temp file first so a crash never leaves half a config.
    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path).context("saving settings")?;
        Ok(())
    }

    pub fn account_id(&self) -> Result<[u8; 8]> {
        decode_account_id(&self.psn_account_id)
    }

    pub fn pairing(&self) -> Option<Pairing> {
        let p = self.pairing.as_ref()?;
        let rk = B64.decode(&p.regist_key).ok()?;
        let mk = B64.decode(&p.rp_key).ok()?;
        Some(Pairing {
            regist_key: rk.try_into().ok()?,
            rp_key: mk.try_into().ok()?,
            nickname: p.nickname.clone(),
        })
    }

    pub fn set_pairing(&mut self, p: &Pairing) {
        self.pairing = Some(SavedPairing {
            regist_key: B64.encode(p.regist_key),
            rp_key: B64.encode(p.rp_key),
            nickname: p.nickname.clone(),
        });
    }
}

pub fn decode_account_id(s: &str) -> Result<[u8; 8]> {
    let bytes = B64
        .decode(s.trim())
        .map_err(|_| anyhow!("That isn't a valid account ID"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("An account ID is 8 bytes (12 characters of Base64)"))
}

pub fn encode_account_id(id: [u8; 8]) -> String {
    B64.encode(id)
}
