use crate::components::constants::TEAM_IDS;
use crate::components::standings::Team;
use crate::state::app_settings::AppSettings;
use anyhow::Context;
use chrono::{TimeZone, Utc};
use chrono_tz::America::Los_Angeles;
use chrono_tz::{OffsetName, Tz};
use directories::ProjectDirs;
use log::{LevelFilter, error};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Off,
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ConfigFile {
    /// See the `TEAM_NAMES` map in `components/constants.rs` for options.
    pub favorite_team: Option<String>,

    /// Timezone to display game start times in. Common options are:
    /// * "US/Pacific"
    /// * "US/Mountain"
    /// * "US/Central"
    /// * "US/Eastern"
    ///
    /// For the full list see https://en.wikipedia.org/wiki/List_of_tz_database_time_zones.
    pub timezone: Option<Tz>,

    /// Optional log level to use. If not present, the default is `Error`.
    /// Set the level using a lowercase string, e.g. "error".
    pub log_level: Option<LogLevel>,
    /// Optional shell command to launch a TV stream for the selected game.
    /// Supported templates: {team}, {home}, {away}, {game_id}
    pub tv_launch_command: Option<String>,
    /// Optional shell command to launch a radio stream for the selected game.
    /// Supported templates: {team}, {home}, {away}, {game_id}
    pub radio_launch_command: Option<String>,
    /// Optional MLB.tv username for native playback.
    pub mlb_username: Option<String>,
    /// Optional MLB.tv password for native playback.
    pub mlb_password: Option<String>,
    /// Optional media player command for native playback via streamlink.
    pub media_player: Option<String>,
    /// Optional media player command for native radio playback.
    pub radio_player: Option<String>,
    /// Optional streamlink executable path.
    pub streamlink_command: Option<String>,
    /// Preferred stream quality for native playback.
    pub stream_resolution: Option<String>,
    /// Optional comma-separated extra streamlink args.
    pub streamlink_extra_args: Option<String>,
    /// Optional hls audio selection passed to streamlink.
    pub streamlink_hls_audio_select: Option<String>,
}

impl Default for ConfigFile {
    fn default() -> Self {
        Self {
            favorite_team: None,
            timezone: Some(ConfigFile::DEFAULT_TIMEZONE),
            log_level: None,
            tv_launch_command: None,
            radio_launch_command: None,
            mlb_username: None,
            mlb_password: None,
            media_player: None,
            radio_player: None,
            streamlink_command: None,
            stream_resolution: None,
            streamlink_extra_args: None,
            streamlink_hls_audio_select: None,
        }
    }
}

#[allow(clippy::from_over_into)]
impl Into<AppSettings> for ConfigFile {
    fn into(self) -> AppSettings {
        let favorite_team = self.validate_favorite_team();
        let timezone = self.validate_timezone();
        let timezone_abbreviation = self.get_timezone_abbreviation();
        let log_level = self.validate_log_level();
        let compat = MlbvCompatConfig::load();
        let media_player = self
            .media_player
            .or(compat.video_player)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| Some("mpv".to_string()));
        let radio_player = self
            .radio_player
            .or(compat.audio_player)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| media_player.clone());

        AppSettings {
            favorite_team,
            full_screen: false,
            timezone,
            timezone_abbreviation,
            log_level,
            tv_launch_command: self.tv_launch_command,
            radio_launch_command: self.radio_launch_command,
            mlb_username: self
                .mlb_username
                .or(compat.username)
                .filter(|value| !value.trim().is_empty()),
            mlb_password: self
                .mlb_password
                .or(compat.password)
                .filter(|value| !value.trim().is_empty()),
            media_player,
            radio_player,
            streamlink_command: self
                .streamlink_command
                .filter(|value| !value.trim().is_empty())
                .or_else(|| Some("streamlink".to_string())),
            stream_resolution: self
                .stream_resolution
                .or(compat.resolution)
                .filter(|value| !value.trim().is_empty())
                .or_else(|| Some("720p_alt".to_string())),
            streamlink_extra_args: self
                .streamlink_extra_args
                .or(compat.streamlink_extra_args)
                .filter(|value| !value.trim().is_empty()),
            streamlink_hls_audio_select: self
                .streamlink_hls_audio_select
                .or(compat.streamlink_hls_audio_select)
                .filter(|value| !value.trim().is_empty())
                .or_else(|| Some("*".to_string())),
        }
    }
}

static CONFIG_FILE_LOCATION: OnceLock<Option<PathBuf>> = OnceLock::new();

impl ConfigFile {
    const DEFAULT_TIMEZONE: Tz = Los_Angeles;
    const CONFIG_FILE_NAME: &'static str = "mlbt.toml";

    pub fn load_from_file() -> anyhow::Result<ConfigFile> {
        if let Some(path) = Self::get_config_location() {
            if !path.exists() {
                Self::generate_config_file(&path)?;
            }
            Self::load_config_file(&path)
        } else {
            anyhow::bail!("could not find config file");
        }
    }

    fn validate_favorite_team(&self) -> Option<Team> {
        if let Some(favorite) = &self.favorite_team
            && let Some(team) = TEAM_IDS.get(favorite.as_str())
        {
            return Some(*team);
        }
        None
    }

    fn validate_timezone(&self) -> Tz {
        self.timezone.unwrap_or(Self::DEFAULT_TIMEZONE)
    }

    fn validate_log_level(&self) -> Option<LevelFilter> {
        self.log_level.map(|level| match level {
            LogLevel::Off => LevelFilter::Off,
            LogLevel::Trace => LevelFilter::Trace,
            LogLevel::Debug => LevelFilter::Debug,
            LogLevel::Info => LevelFilter::Info,
            LogLevel::Warn => LevelFilter::Warn,
            LogLevel::Error => LevelFilter::Error,
        })
    }

    /// Get the abbreviated name of the configured timezone, (e.g. "PST" or "PDT")
    fn get_timezone_abbreviation(&self) -> String {
        let tz = self.timezone.unwrap_or(Self::DEFAULT_TIMEZONE);
        let now = Utc::now().with_timezone(&tz).naive_utc();
        let offset = tz.offset_from_utc_datetime(&now);
        offset.abbreviation().unwrap_or("~~").to_string()
    }

    /// Generate the path of the config file for the current operating system:
    /// * Linux:   /home/alice/.config/mlbt/mlbt.toml
    /// * Windows: C:\Users\Alice\AppData\Roaming\mlbt\mlbt.toml
    /// * macOS:   /Users/Alice/Library/Application Support/mlbt/mlbt.toml
    pub fn get_config_location() -> Option<PathBuf> {
        CONFIG_FILE_LOCATION
            .get_or_init(|| {
                if let Some(proj_dirs) = ProjectDirs::from("", "", "mlbt") {
                    let dir = proj_dirs.config_dir();
                    if !dir.exists()
                        && let Err(err) = std::fs::create_dir_all(dir)
                    {
                        error!("could not create config dir: {err:?}");
                    }
                    let config_file = dir.join(Self::CONFIG_FILE_NAME);
                    Some(config_file)
                } else {
                    error!("could not get valid home directory for config file");
                    None
                }
            })
            .clone()
    }

    fn generate_config_file(path: &PathBuf) -> anyhow::Result<()> {
        let contents =
            toml::to_string(&ConfigFile::default()).context("could not serialize config")?;
        let contents =
            format!("# See https://github.com/mlb-rs/mlbt#config for options\n{contents}");
        std::fs::write(path, contents).context("could not write config file")
    }

    fn load_config_file(path: &PathBuf) -> anyhow::Result<Self> {
        let contents = std::fs::read_to_string(path).context("could not read config file")?;
        toml::from_str(&contents).context("could not deserialize config file")
    }
}

#[derive(Default)]
struct MlbvCompatConfig {
    username: Option<String>,
    password: Option<String>,
    video_player: Option<String>,
    audio_player: Option<String>,
    resolution: Option<String>,
    streamlink_extra_args: Option<String>,
    streamlink_hls_audio_select: Option<String>,
}

impl MlbvCompatConfig {
    fn load() -> Self {
        let Some(home_dir) = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()) else {
            return Self::default();
        };
        let path = home_dir.join(".config").join("mlbv").join("config");
        let Ok(contents) = std::fs::read_to_string(path) else {
            return Self::default();
        };

        let mut compat = Self::default();
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().to_string();
            match key.trim() {
                "username" => compat.username = Some(value),
                "password" => compat.password = Some(value),
                "video_player" => compat.video_player = Some(value),
                "audio_player" => compat.audio_player = Some(value),
                "resolution" => compat.resolution = Some(value),
                "streamlink_extra_args" => compat.streamlink_extra_args = Some(value),
                "streamlink_hls_audio_select" => {
                    compat.streamlink_hls_audio_select = Some(value)
                }
                _ => {}
            }
        }

        compat
    }
}
