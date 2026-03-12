use crate::components::schedule::ScheduleRow;
use crate::state::app_settings::AppSettings;
use crate::state::app_state::HomeOrAway;
use mlbt_api::media::{MediaCredentials, MediaSession, MediaType, ResolveStreamRequest};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use tokio::sync::Mutex;

#[derive(Copy, Clone, Debug)]
pub enum FeedKind {
    Tv,
    Radio,
}

impl FeedKind {
    fn as_str(self) -> &'static str {
        match self {
            FeedKind::Tv => "tv",
            FeedKind::Radio => "radio",
        }
    }

    fn media_type(self) -> MediaType {
        match self {
            FeedKind::Tv => MediaType::Video,
            FeedKind::Radio => MediaType::Audio,
        }
    }
}

static NATIVE_SESSION: OnceLock<Mutex<Option<MediaSession>>> = OnceLock::new();

pub async fn launch_for_selection(
    settings: &AppSettings,
    row: &ScheduleRow,
    active_team: HomeOrAway,
    kind: FeedKind,
) -> Result<String, String> {
    if let Some(credentials) = native_credentials(settings) {
        let team = match active_team {
            HomeOrAway::Home => row.home_team,
            HomeOrAway::Away => row.away_team,
        };
        let request = ResolveStreamRequest {
            game_pk: row.game_id,
            team_id: team.id,
            media_id: None,
            preferred_feed: None,
            media_type: kind.media_type(),
        };
        let resolved = resolve_native_stream(credentials, request).await?;
        let command = spawn_streamlink_for_resolved(settings, &resolved, kind)?;
        return Ok(command);
    }

    launch_external_for_selection(settings, row, active_team, kind)
}

fn native_credentials(settings: &AppSettings) -> Option<MediaCredentials> {
    let username = settings.mlb_username.clone()?;
    let password = settings.mlb_password.clone()?;
    Some(MediaCredentials { username, password })
}

async fn resolve_native_stream(
    credentials: MediaCredentials,
    request: ResolveStreamRequest,
) -> Result<mlbt_api::media::ResolvedStream, String> {
    let cell = NATIVE_SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().await;

    let replace_session = guard
        .as_ref()
        .map(|session| session.credentials() != &credentials)
        .unwrap_or(true);

    if replace_session {
        *guard = Some(MediaSession::new(credentials).map_err(|err| err.to_string())?);
    }

    let session = guard
        .as_mut()
        .ok_or_else(|| "failed to initialize native MLB session".to_string())?;
    session
        .resolve_stream(request)
        .await
        .map_err(|err| format!("native MLB playback failed: {err}"))
}

fn launch_external_for_selection(
    settings: &AppSettings,
    row: &ScheduleRow,
    active_team: HomeOrAway,
    kind: FeedKind,
) -> Result<String, String> {
    let configured_cmd = match kind {
        FeedKind::Tv => settings.tv_launch_command.as_deref(),
        FeedKind::Radio => settings.radio_launch_command.as_deref(),
    }
    .ok_or_else(|| {
        format!(
            "no {} launch command configured and no MLB credentials available. Set '{}' or add native MLB credentials in config.",
            kind.as_str(),
            match kind {
                FeedKind::Tv => "tv_launch_command",
                FeedKind::Radio => "radio_launch_command",
            }
        )
    })?;

    let selected_team = match active_team {
        HomeOrAway::Home => row.home_team.abbreviation,
        HomeOrAway::Away => row.away_team.abbreviation,
    };

    let cmd = configured_cmd
        .replace("{team}", selected_team)
        .replace("{home}", row.home_team.abbreviation)
        .replace("{away}", row.away_team.abbreviation)
        .replace("{game_id}", &row.game_id.to_string());

    spawn_shell_command(&cmd)?;
    Ok(cmd)
}

fn spawn_streamlink_for_resolved(
    settings: &AppSettings,
    resolved: &mlbt_api::media::ResolvedStream,
    kind: FeedKind,
) -> Result<String, String> {
    let streamlink = settings
        .streamlink_command
        .clone()
        .unwrap_or_else(|| "streamlink".to_string());
    let player = match kind {
        FeedKind::Tv => settings.media_player.clone(),
        FeedKind::Radio => settings.radio_player.clone().or_else(|| settings.media_player.clone()),
    };
    let resolution = settings
        .stream_resolution
        .clone()
        .unwrap_or_else(|| "720p_alt".to_string());

    let mut args = vec![
        "--http-cookie".to_string(),
        format!("Authorization={}", resolved.access_token),
        "--http-header".to_string(),
        format!("User-Agent={}", resolved.user_agent),
        "--stream-timeout".to_string(),
        "600".to_string(),
        "--stream-segment-timeout".to_string(),
        "60".to_string(),
    ];

    if let Some(cookie_header) = &resolved.cookie_header {
        for cookie in cookie_header.split(';').map(str::trim).filter(|value| !value.is_empty()) {
            args.push("--http-cookie".to_string());
            args.push(cookie.to_string());
        }
    }

    if let Some(extra_args) = settings.streamlink_extra_args.as_deref() {
        for arg in extra_args.split(',').map(str::trim).filter(|value| !value.is_empty()) {
            args.push(arg.to_string());
        }
    } else {
        args.push("--player-no-close".to_string());
    }

    if let Some(player) = player.filter(|value| !value.trim().is_empty()) {
        args.push("--player".to_string());
        args.push(player.clone());
        if matches!(kind, FeedKind::Radio) && player.trim_start().starts_with("mpv") {
            args.push("--player-args".to_string());
            args.push("--force-window=immediate".to_string());
        }
    }

    if let Some(audio_select) = settings.streamlink_hls_audio_select.as_deref()
        && !audio_select.trim().is_empty()
    {
        args.push("--hls-audio-select".to_string());
        args.push(audio_select.to_string());
    }

    args.push(resolved.stream_url.clone());
    args.push(resolution);

    let display_command = format!("{streamlink} {}", args.join(" "));
    Command::new(&streamlink)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("failed to launch native playback: {err}"))?;

    Ok(display_command)
}

#[cfg(windows)]
fn spawn_shell_command(command: &str) -> Result<(), String> {
    Command::new("cmd")
        .args(["/C", command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("failed to launch command '{command}': {err}"))
}

#[cfg(not(windows))]
fn spawn_shell_command(command: &str) -> Result<(), String> {
    Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("failed to launch command '{command}': {err}"))
}
