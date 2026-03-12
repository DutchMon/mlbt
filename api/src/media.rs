use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, ORIGIN, USER_AGENT};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::Duration as StdDuration;
use url::form_urlencoded::Serializer;

const USER_AGENT_OKHTTP: &str = "okhttp/3.12.1";
const USER_AGENT_PC: &str =
    "Mozilla/5.0 (Windows NT 6.1; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/48.0.2564.97 Safari/537.36";
const PLATFORM: &str = "macintosh";
const BAM_SDK_VERSION: &str = "3.4";
const MLB_API_KEY_URL: &str = "https://www.mlb.com/tv/g490865/";
const MLB_OKTA_URL: &str = "https://www.mlbstatic.com/mlb.com/vendor/mlb-okta/mlb-okta.js";
const AUTHN_URL: &str = "https://ids.mlb.com/api/v1/authn";
const OKTA_AUTHORIZE_URL: &str = "https://ids.mlb.com/oauth2/aus1m088yK07noBfh356/v1/authorize";
const OKTA_TOKEN_URL: &str = "https://ids.mlb.com/oauth2/aus1m088yK07noBfh356/v1/token";
const MEDIA_GATEWAY_GRAPHQL_URL: &str = "https://media-gateway.mlb.com/graphql";
const PKCE_CODE_VERIFIER: &str = "mlbt_native_pkce_verifier_2026_stage2_local_media_bridge";
const PKCE_CODE_CHALLENGE: &str = "rW624bycTYZHmsVrrl5WlyEcwwoZSSXbN8VIbCaQfb8";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaCredentials {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Video,
    Audio,
}

impl MediaType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Video => "VIDEO",
            Self::Audio => "AUDIO",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolveStreamRequest {
    pub game_pk: u64,
    pub team_id: u16,
    pub media_id: Option<String>,
    pub preferred_feed: Option<String>,
    pub media_type: MediaType,
}

#[derive(Debug, Clone)]
pub struct ResolvedStream {
    pub stream_url: String,
    pub access_token: String,
    pub cookie_header: Option<String>,
    pub user_agent: String,
    pub media_id: String,
    pub feed_type: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaAvailabilityStatus {
    Playable,
    TooEarly,
    ConcurrentLimit,
    Blackout,
    SubscriptionRequired,
    Unavailable,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAvailability {
    pub status: MediaAvailabilityStatus,
    pub detail: Option<String>,
    pub media_id: Option<String>,
    pub feed_type: Option<String>,
}

#[derive(Debug)]
pub enum MediaError {
    InvalidCredentials,
    Request(reqwest::Error),
    Parse(String),
    MissingField(&'static str),
    Api(String),
    FeedUnavailable(String),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaError::InvalidCredentials => write!(f, "MLB credentials are missing"),
            MediaError::Request(err) => write!(f, "{err}"),
            MediaError::Parse(message) => write!(f, "{message}"),
            MediaError::MissingField(field) => write!(f, "missing expected MLB field: {field}"),
            MediaError::Api(message) => write!(f, "{message}"),
            MediaError::FeedUnavailable(feed) => write!(f, "requested feed is not available: {feed}"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<reqwest::Error> for MediaError {
    fn from(value: reqwest::Error) -> Self {
        Self::Request(value)
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SessionState {
    api_key: Option<String>,
    client_api_key: Option<String>,
    okta_client_id: Option<String>,
    access_token: Option<String>,
    access_token_expiry: Option<DateTime<Utc>>,
    session_token: Option<String>,
}

pub struct MediaSession {
    credentials: MediaCredentials,
    client: Client,
    cookie_jar: Arc<Jar>,
    state: SessionState,
}

impl MediaSession {
    pub fn new(credentials: MediaCredentials) -> Result<Self, MediaError> {
        if credentials.username.trim().is_empty() || credentials.password.trim().is_empty() {
            return Err(MediaError::InvalidCredentials);
        }

        let cookie_jar = Arc::new(Jar::default());
        let client = Client::builder()
            .cookie_provider(cookie_jar.clone())
            .user_agent(USER_AGENT_OKHTTP)
            .timeout(StdDuration::from_secs(20))
            .build()?;

        Ok(Self {
            credentials,
            client,
            cookie_jar,
            state: SessionState::default(),
        })
    }

    pub fn credentials(&self) -> &MediaCredentials {
        &self.credentials
    }

    pub async fn resolve_stream(
        &mut self,
        request: ResolveStreamRequest,
    ) -> Result<ResolvedStream, MediaError> {
        self.ensure_access_token().await?;
        let selected_feed = if let Some(media_id) = request
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            SelectedFeed {
                media_id: media_id.to_string(),
                feed_type: request
                    .preferred_feed
                    .clone()
                    .unwrap_or_else(|| request.media_type.as_str().to_ascii_lowercase()),
                media_state: "ON".to_string(),
            }
        } else {
            let game_content = self.get_game_content(request.game_pk).await?;
            debug_media_feeds(
                "resolve_stream.content_search",
                request.game_pk,
                &request,
                &game_content,
            );
            select_feed(&game_content, &request)?
        };
        debug_media_selected_feed("resolve_stream.selected_feed", request.game_pk, &selected_feed);
        let (device_id, session_id) = self.init_session().await?;
        let stream_url = self
            .lookup_stream_url(&selected_feed.media_id, &device_id, &session_id)
            .await?;
        debug_media_line(format_args!(
            "resolve_stream.playback_ok gamePk={} mediaId={} feedType={}",
            request.game_pk, selected_feed.media_id, selected_feed.feed_type
        ));
        let cookie_header = Url::parse(&stream_url)
            .ok()
            .and_then(|url| self.cookie_jar.cookies(&url))
            .and_then(|value| value.to_str().ok().map(str::to_owned));

        Ok(ResolvedStream {
            stream_url,
            access_token: self
                .state
                .access_token
                .clone()
                .ok_or(MediaError::MissingField("access_token"))?,
            cookie_header,
            user_agent: USER_AGENT_PC.to_string(),
            media_id: selected_feed.media_id,
            feed_type: selected_feed.feed_type,
        })
    }

    pub async fn check_stream_availability(
        &mut self,
        request: ResolveStreamRequest,
    ) -> Result<MediaAvailability, MediaError> {
        self.ensure_access_token().await?;

        let game_content = self.get_game_content(request.game_pk).await?;
        debug_media_feeds(
            "check_stream_availability.content_search",
            request.game_pk,
            &request,
            &game_content,
        );
        let selected_feed = if let Some(media_id) = request
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            game_content
                .iter()
                .find(|feed| {
                    feed.media_id == media_id
                        && feed
                            .media_state
                            .media_type
                            .eq_ignore_ascii_case(request.media_type.as_str())
                })
                .map(|feed| SelectedFeed {
                    media_id: feed.media_id.clone(),
                    feed_type: feed.feed_type.clone(),
                    media_state: feed.media_state.state.clone(),
                })
                .ok_or_else(|| MediaError::FeedUnavailable(media_id.to_string()))?
        } else {
            select_feed_for_probe(&game_content, &request)?
        };
        debug_media_selected_feed(
            "check_stream_availability.selected_feed",
            request.game_pk,
            &selected_feed,
        );

        let media_state = selected_feed.media_state.clone();
        let should_probe_despite_state = should_probe_despite_media_state(&media_state);

        if !media_state.eq_ignore_ascii_case("ON") && !should_probe_despite_state {
            return Ok(MediaAvailability {
                status: classify_feed_state(&media_state),
                detail: Some(format!(
                    "MLB reports this feed is currently {}.",
                    media_state
                )),
                media_id: Some(selected_feed.media_id),
                feed_type: Some(selected_feed.feed_type),
            });
        }

        let (device_id, session_id) = self.init_session().await?;
        match self
            .lookup_stream_url(&selected_feed.media_id, &device_id, &session_id)
            .await
        {
            Ok(_) => {
                debug_media_line(format_args!(
                    "check_stream_availability.playback_ok gamePk={} mediaId={} feedType={} mediaState={}",
                    request.game_pk, selected_feed.media_id, selected_feed.feed_type, media_state
                ));
                Ok(MediaAvailability {
                    status: MediaAvailabilityStatus::Playable,
                    detail: None,
                    media_id: Some(selected_feed.media_id),
                    feed_type: Some(selected_feed.feed_type),
                })
            }
            Err(error) => {
                let status = classify_media_error_for_state(&error, &media_state);
                let detail = format_availability_error_detail(&media_state, &error);
                debug_media_line(format_args!(
                    "check_stream_availability.playback_err gamePk={} mediaId={} feedType={} mediaState={} status={:?} error={}",
                    request.game_pk, selected_feed.media_id, selected_feed.feed_type, media_state, status, detail
                ));
                Ok(MediaAvailability {
                    status,
                    detail: Some(detail),
                    media_id: Some(selected_feed.media_id),
                    feed_type: Some(selected_feed.feed_type),
                })
            }
        }
    }

    async fn ensure_access_token(&mut self) -> Result<(), MediaError> {
        let needs_refresh = self
            .state
            .access_token_expiry
            .map(|expiry| expiry <= Utc::now() + Duration::minutes(1))
            .unwrap_or(true)
            || self.state.access_token.is_none();

        if !needs_refresh {
            return Ok(());
        }

        self.refresh_access_token().await
    }

    async fn refresh_access_token(&mut self) -> Result<(), MediaError> {
        let keys_page = self.client.get(MLB_API_KEY_URL).send().await?.text().await?;
        self.state.api_key = extract_api_key(&keys_page, &api_key_regex())?;
        self.state.client_api_key = extract_api_key(&keys_page, &client_api_key_regex())?;

        let okta_script = self.client.get(MLB_OKTA_URL).send().await?.text().await?;
        self.state.okta_client_id = extract_api_key(&okta_script, &okta_client_id_regex())?;

        let session_token = self.login().await?;
        self.state.session_token = Some(session_token.clone());

        let auth_code = self.get_okta_code(&session_token).await?;
        let token = self.get_okta_token(&auth_code).await?;
        self.state.access_token = Some(token.access_token);
        self.state.access_token_expiry =
            Some(Utc::now() + Duration::seconds(token.expires_in.max(300)));
        Ok(())
    }

    async fn login(&self) -> Result<String, MediaError> {
        let response = self
            .client
            .post(AUTHN_URL)
            .json(&json!({
                "username": self.credentials.username,
                "password": self.credentials.password,
                "options": {
                    "multiOptionalFactorEnroll": false,
                    "warnBeforePasswordExpired": true,
                }
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(MediaError::Api(format!(
                "MLB auth failed with status {}",
                response.status()
            )));
        }

        let authn: AuthnResponse = response.json().await?;
        if let Some(error) = authn.error_summary {
            return Err(MediaError::Api(error));
        }

        match (authn.status.as_deref(), authn.session_token) {
            (Some("SUCCESS"), Some(token)) => Ok(token),
            _ => Err(MediaError::Parse(
                "MLB auth did not return a session token".to_string(),
            )),
        }
    }

    async fn get_okta_code(&self, session_token: &str) -> Result<String, MediaError> {
        let client_id = self
            .state
            .okta_client_id
            .as_deref()
            .ok_or(MediaError::MissingField("okta_client_id"))?;
        let params = vec![
            ("client_id", client_id),
            ("redirect_uri", "https://www.mlb.com/login"),
            ("response_type", "code"),
            ("response_mode", "okta_post_message"),
            ("state", "mlbt"),
            ("nonce", "mlbt"),
            ("prompt", "none"),
            ("sessionToken", session_token),
            ("scope", "openid email"),
            ("code_challenge", PKCE_CODE_CHALLENGE),
            ("code_challenge_method", "S256"),
        ];
        let url = Url::parse_with_params(OKTA_AUTHORIZE_URL, params)
            .map_err(|err| MediaError::Parse(err.to_string()))?;

        let response = self
            .client
            .get(url)
            .send()
            .await?
            .text()
            .await?;

        if response.contains("data.error = 'login_required'") {
            return Err(MediaError::Api("MLB login requires reauthentication".to_string()));
        }

        let marker = "data.code = '";
        let start = response
            .find(marker)
            .ok_or_else(|| MediaError::Parse("could not find Okta auth code".to_string()))?
            + marker.len();
        let rest = &response[start..];
        let end = rest
            .find('\'')
            .ok_or_else(|| MediaError::Parse("could not parse Okta auth code".to_string()))?;
        Ok(rest[..end].to_string())
    }

    async fn get_okta_token(&self, code: &str) -> Result<TokenResponse, MediaError> {
        let client_id = self
            .state
            .okta_client_id
            .as_deref()
            .ok_or(MediaError::MissingField("okta_client_id"))?;
        let body = Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", "https://www.mlb.com/login")
            .append_pair("grant_type", "authorization_code")
            .append_pair("code_verifier", PKCE_CODE_VERIFIER)
            .append_pair("code", code)
            .finish();

        let response = self
            .client
            .post(OKTA_TOKEN_URL)
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/x-www-form-urlencoded"),
            )
            .body(body)
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "<unavailable>".to_string());
            return Err(MediaError::Api(format!(
                "MLB token exchange failed with status {status}: {body}"
            )));
        }

        let token: TokenResponse = response.json().await?;
        if token.access_token.is_empty() {
            return Err(MediaError::Parse(
                "MLB token exchange returned an empty access token".to_string(),
            ));
        }
        Ok(token)
    }

    async fn get_game_content(&self, game_pk: u64) -> Result<Vec<GameContentFeed>, MediaError> {
        let response = self
            .client
            .post(MEDIA_GATEWAY_GRAPHQL_URL)
            .headers(self.gateway_headers()?)
            .json(&json!({
                "operationName": "contentSearch",
                "query": "query contentSearch($query: String!, $limit: Int = 10, $skip: Int = 0) {\n    contentSearch(\n        query: $query\n        limit: $limit\n        skip: $skip\n    ) {\n        total\n        content {\n            audioTracks {\n                language\n                name\n                renditionName\n                trackType\n            }\n            contentId\n            mediaId\n            contentType\n            contentRestrictions\n            contentRestrictionDetails {\n                code\n                details\n            }\n            sportId\n            feedType\n            callSign\n            mediaState {\n                state\n                mediaType\n                contentExperience\n            }\n            fields {\n                name\n                value\n            }\n            milestones {\n                milestoneType\n                relativeTime\n                absoluteTime\n                title\n                keywords {\n                    name\n                    value\n                }\n            }\n        }\n    }\n  }",
                "variables": {
                    "limit": 16,
                    "query": format!("GamePk={game_pk} AND ContentType=\"GAME\" RETURNING HomeTeamId, HomeTeamName, AwayTeamId, AwayTeamName, Date, MediaType, ContentExperience, MediaState, PartnerCallLetters"),
                }
            }))
            .send()
            .await?;

        let payload: ContentSearchResponse = response.json().await?;
        if let Some(errors) = payload.errors {
            return Err(MediaError::Api(format!("MLB contentSearch error: {errors:?}")));
        }

        payload
            .data
            .and_then(|data| data.content_search.map(|search| search.content))
            .ok_or(MediaError::MissingField("contentSearch.content"))
    }

    async fn init_session(&self) -> Result<(String, String), MediaError> {
        let response = self
            .client
            .post(MEDIA_GATEWAY_GRAPHQL_URL)
            .headers(self.gateway_headers()?)
            .json(&json!({
                "operationName": "initSession",
                "query": "mutation initSession($device: InitSessionInput!, $clientType: ClientType!, $experience: ExperienceTypeInput) {\n    initSession(device: $device, clientType: $clientType, experience: $experience) {\n        deviceId\n        sessionId\n    }\n  }",
                "variables": {
                    "device": {},
                    "clientType": "WEB",
                }
            }))
            .send()
            .await?;

        let payload: InitSessionResponse = response.json().await?;
        if let Some(errors) = payload.errors {
            return Err(MediaError::Api(format!("MLB initSession error: {errors:?}")));
        }

        let session = payload
            .data
            .and_then(|data| data.init_session)
            .ok_or(MediaError::MissingField("initSession"))?;
        Ok((session.device_id, session.session_id))
    }

    async fn lookup_stream_url(
        &self,
        media_id: &str,
        device_id: &str,
        session_id: &str,
    ) -> Result<String, MediaError> {
        let response = self
            .client
            .post(MEDIA_GATEWAY_GRAPHQL_URL)
            .headers(self.gateway_headers()?)
            .json(&json!({
                "operationName": "initPlaybackSession",
                "query": "mutation initPlaybackSession(\n        $adCapabilities: [AdExperienceType]\n        $mediaId: String!\n        $deviceId: String!\n        $sessionId: String!\n        $quality: PlaybackQuality\n    ) {\n        initPlaybackSession(\n            adCapabilities: $adCapabilities\n            mediaId: $mediaId\n            deviceId: $deviceId\n            sessionId: $sessionId\n            quality: $quality\n        ) {\n            playback {\n                url\n            }\n        }\n    }",
                "variables": {
                    "adCapabilities": ["GOOGLE_STANDALONE_AD_PODS"],
                    "deviceId": device_id,
                    "mediaId": media_id,
                    "quality": "PLACEHOLDER",
                    "sessionId": session_id,
                }
            }))
            .send()
            .await?;

        let payload: PlaybackSessionResponse = response.json().await?;
        if let Some(errors) = payload.errors {
            return Err(MediaError::Api(format!(
                "MLB initPlaybackSession error: {errors:?}"
            )));
        }

        payload
            .data
            .and_then(|data| data.playback_session)
            .and_then(|session| session.playback)
            .map(|playback| playback.url)
            .ok_or(MediaError::MissingField(
                "initPlaybackSession.playback.url",
            ))
    }

    fn gateway_headers(&self) -> Result<HeaderMap, MediaError> {
        let access_token = self
            .state
            .access_token
            .as_deref()
            .ok_or(MediaError::MissingField("access_token"))?;

        let mut headers = HeaderMap::new();
        headers.insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {access_token}"))
                .map_err(|err| MediaError::Parse(err.to_string()))?,
        );
        headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_OKHTTP));
        headers.insert(
            "x-bamsdk-version",
            HeaderValue::from_static(BAM_SDK_VERSION),
        );
        headers.insert("x-bamsdk-platform", HeaderValue::from_static(PLATFORM));
        headers.insert(ORIGIN, HeaderValue::from_static("https://www.mlb.com"));
        Ok(headers)
    }
}

#[derive(Debug, Clone)]
struct SelectedFeed {
    media_id: String,
    feed_type: String,
    media_state: String,
}

fn select_feed(
    feeds: &[GameContentFeed],
    request: &ResolveStreamRequest,
) -> Result<SelectedFeed, MediaError> {
    select_feed_internal(feeds, request, false)
}

fn select_feed_for_probe(
    feeds: &[GameContentFeed],
    request: &ResolveStreamRequest,
) -> Result<SelectedFeed, MediaError> {
    select_feed_internal(feeds, request, true)
}

fn select_feed_internal(
    feeds: &[GameContentFeed],
    request: &ResolveStreamRequest,
    include_off: bool,
) -> Result<SelectedFeed, MediaError> {
    let desired_feed = request
        .preferred_feed
        .as_deref()
        .map(|feed| feed.to_ascii_uppercase());
    let desired_feed = desired_feed.as_deref().map(normalize_requested_feed);

    let typed: Vec<&GameContentFeed> = feeds
        .iter()
        .filter(|feed| feed.media_state.media_type.eq_ignore_ascii_case(request.media_type.as_str()))
        .collect();

    if typed.is_empty() {
        return Err(MediaError::FeedUnavailable(request.media_type.as_str().to_string()));
    }

    let candidates: Vec<&GameContentFeed> = if include_off {
        typed.clone()
    } else {
        typed
            .iter()
            .copied()
            .filter(|feed| !feed.media_state.state.eq_ignore_ascii_case("OFF"))
            .collect()
    };

    if candidates.is_empty() {
        return Err(MediaError::FeedUnavailable(request.media_type.as_str().to_string()));
    }

    let searchable = if include_off { &typed } else { &candidates };

    let found = if let Some(feed_type) = desired_feed {
        searchable
            .iter()
            .copied()
            .find(|feed| feed.feed_type.eq_ignore_ascii_case(feed_type))
            .ok_or_else(|| MediaError::FeedUnavailable(feed_type.to_string()))?
    } else {
        candidates
            .iter()
            .copied()
            .find(|feed| {
                (feed.feed_type.eq_ignore_ascii_case("AWAY")
                    && field_matches(feed, "AwayTeamId", request.team_id))
                    || (feed.feed_type.eq_ignore_ascii_case("HOME")
                        && field_matches(feed, "HomeTeamId", request.team_id))
            })
            .unwrap_or(candidates[0])
    };

    Ok(SelectedFeed {
        media_id: found.media_id.clone(),
        feed_type: found.feed_type.clone(),
        media_state: found.media_state.state.clone(),
    })
}

fn classify_feed_state(state: &str) -> MediaAvailabilityStatus {
    let normalized = state.trim().to_ascii_uppercase();
    match normalized.as_str() {
        "ON" => MediaAvailabilityStatus::Playable,
        "OFF" | "PRE" | "PREGAME" | "SCHEDULED" | "UPCOMING" => MediaAvailabilityStatus::TooEarly,
        _ => MediaAvailabilityStatus::Unavailable,
    }
}

fn should_probe_despite_media_state(state: &str) -> bool {
    let normalized = state.trim();
    normalized.eq_ignore_ascii_case("OFF")
        || normalized.eq_ignore_ascii_case("ARCHIVE")
        || normalized.eq_ignore_ascii_case("MEDIA_ARCHIVE")
}

fn classify_media_error(error: &MediaError) -> MediaAvailabilityStatus {
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("concurrent stream limit reached") {
        return MediaAvailabilityStatus::ConcurrentLimit;
    }
    if message.contains("blackout") {
        return MediaAvailabilityStatus::Blackout;
    }
    if message.contains("subscription") || message.contains("entitlement") {
        return MediaAvailabilityStatus::SubscriptionRequired;
    }
    if message.contains("too early")
        || message.contains("no feeds available")
        || message.contains("requested feed is not available")
    {
        return MediaAvailabilityStatus::TooEarly;
    }
    if matches!(error, MediaError::FeedUnavailable(_)) {
        return MediaAvailabilityStatus::Unavailable;
    }
    MediaAvailabilityStatus::Error
}

fn classify_media_error_for_state(error: &MediaError, media_state: &str) -> MediaAvailabilityStatus {
    let classified = classify_media_error(error);
    if media_state.trim().eq_ignore_ascii_case("OFF")
        && classified == MediaAvailabilityStatus::TooEarly
    {
        return MediaAvailabilityStatus::Unavailable;
    }
    classified
}

fn format_availability_error_detail(media_state: &str, error: &MediaError) -> String {
    if media_state.trim().eq_ignore_ascii_case("OFF") {
        return format!(
            "MLB reports this feed is OFF, and archive playback probe failed: {}",
            error
        );
    }
    error.to_string()
}

fn media_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MLBT_MEDIA_DEBUG")
            .ok()
            .map(|value| {
                let normalized = value.trim().to_ascii_lowercase();
                matches!(normalized.as_str(), "1" | "true" | "yes" | "on")
            })
            .unwrap_or(false)
    })
}

fn debug_media_line(args: fmt::Arguments<'_>) {
    if media_debug_enabled() {
        eprintln!("[mlbt-media-debug] {args}");
    }
}

fn debug_media_feeds(
    label: &str,
    game_pk: u64,
    request: &ResolveStreamRequest,
    feeds: &[GameContentFeed],
) {
    if !media_debug_enabled() {
        return;
    }
    debug_media_line(format_args!(
        "{} gamePk={} request(teamId={}, preferredFeed={:?}, mediaId={:?}, mediaType={}) feedCount={}",
        label,
        game_pk,
        request.team_id,
        request.preferred_feed,
        request.media_id,
        request.media_type.as_str(),
        feeds.len()
    ));
    for feed in feeds {
        debug_media_line(format_args!(
            "  feed mediaId={} feedType={} mediaType={} mediaState={} homeTeamId={:?} awayTeamId={:?}",
            feed.media_id,
            feed.feed_type,
            feed.media_state.media_type,
            feed.media_state.state,
            field_value(feed, "HomeTeamId"),
            field_value(feed, "AwayTeamId"),
        ));
    }
}

fn debug_media_selected_feed(label: &str, game_pk: u64, feed: &SelectedFeed) {
    debug_media_line(format_args!(
        "{} gamePk={} mediaId={} feedType={} mediaState={}",
        label, game_pk, feed.media_id, feed.feed_type, feed.media_state
    ));
}

fn field_value<'a>(feed: &'a GameContentFeed, name: &str) -> Option<&'a str> {
    feed.fields
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|field| field.name == name)
        .and_then(|field| field.value.as_deref())
}

fn normalize_requested_feed(feed: &str) -> &str {
    feed.strip_prefix("AUDIO-").unwrap_or(feed)
}

fn field_matches(feed: &GameContentFeed, name: &str, value: u16) -> bool {
    feed.fields.as_deref().unwrap_or(&[]).iter().any(|field| {
        field.name == name && field.value.as_deref() == Some(&value.to_string())
    })
}

fn extract_api_key(body: &str, regex: &Regex) -> Result<Option<String>, MediaError> {
    let value = regex
        .captures(body)
        .and_then(|captures| captures.get(1).map(|value| value.as_str().to_string()));
    if value.is_none() {
        return Err(MediaError::Parse("could not extract MLB auth key".to_string()));
    }
    Ok(value)
}

fn api_key_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#""x-api-key","value":"([^"]+)""#).unwrap())
}

fn client_api_key_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#""clientApiKey":"([^"]+)""#).unwrap())
}

fn okta_client_id_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#"production:\{clientId:"([^"]+)","#).unwrap())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthnResponse {
    status: Option<String>,
    session_token: Option<String>,
    error_summary: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
}

#[derive(Debug, Deserialize)]
struct GraphQlError {
    #[allow(dead_code)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ContentSearchResponse {
    data: Option<ContentSearchData>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct ContentSearchData {
    #[serde(rename = "contentSearch")]
    content_search: Option<ContentSearchResult>,
}

#[derive(Debug, Deserialize)]
struct ContentSearchResult {
    content: Vec<GameContentFeed>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GameContentFeed {
    media_id: String,
    feed_type: String,
    media_state: FeedMediaState,
    fields: Option<Vec<NameValue>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeedMediaState {
    state: String,
    media_type: String,
}

#[derive(Debug, Deserialize)]
struct NameValue {
    name: String,
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InitSessionResponse {
    data: Option<InitSessionData>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct InitSessionData {
    #[serde(rename = "initSession")]
    init_session: Option<InitSessionPayload>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitSessionPayload {
    device_id: String,
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct PlaybackSessionResponse {
    data: Option<PlaybackSessionData>,
    errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct PlaybackSessionData {
    #[serde(rename = "initPlaybackSession")]
    playback_session: Option<PlaybackSessionPayload>,
}

#[derive(Debug, Deserialize)]
struct PlaybackSessionPayload {
    playback: Option<PlaybackData>,
}

#[derive(Debug, Deserialize)]
struct PlaybackData {
    url: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_feed(
        feed_type: &str,
        media_type: &str,
        state: &str,
        fields: &[(&str, &str)],
    ) -> GameContentFeed {
        GameContentFeed {
            media_id: format!("{feed_type}-id"),
            feed_type: feed_type.to_string(),
            media_state: FeedMediaState {
                state: state.to_string(),
                media_type: media_type.to_string(),
            },
            fields: Some(
                fields
                    .iter()
                    .map(|(name, value)| NameValue {
                        name: (*name).to_string(),
                        value: Some((*value).to_string()),
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn selects_matching_home_video_feed() {
        let feeds = vec![
            sample_feed("AWAY", "VIDEO", "ON", &[("AwayTeamId", "109")]),
            sample_feed("HOME", "VIDEO", "ON", &[("HomeTeamId", "119")]),
        ];
        let selected = select_feed(
            &feeds,
            &ResolveStreamRequest {
                game_pk: 1,
                team_id: 119,
                media_id: None,
                preferred_feed: None,
                media_type: MediaType::Video,
            },
        )
        .unwrap();
        assert_eq!(selected.feed_type, "HOME");
    }

    #[test]
    fn selects_requested_audio_feed_without_prefix() {
        let feeds = vec![
            sample_feed("HOME", "AUDIO", "ON", &[("HomeTeamId", "119")]),
            sample_feed("AWAY", "AUDIO", "ON", &[("AwayTeamId", "109")]),
        ];
        let selected = select_feed(
            &feeds,
            &ResolveStreamRequest {
                game_pk: 1,
                team_id: 109,
                media_id: None,
                preferred_feed: Some("audio-away".to_string()),
                media_type: MediaType::Audio,
            },
        )
        .unwrap();
        assert_eq!(selected.feed_type, "AWAY");
    }

    #[test]
    fn off_state_is_probed_instead_of_auto_too_early() {
        assert!(should_probe_despite_media_state("OFF"));
        assert!(should_probe_despite_media_state("ARCHIVE"));
        assert_eq!(
            classify_media_error_for_state(
                &MediaError::FeedUnavailable("VIDEO".to_string()),
                "OFF"
            ),
            MediaAvailabilityStatus::Unavailable
        );
    }
}
