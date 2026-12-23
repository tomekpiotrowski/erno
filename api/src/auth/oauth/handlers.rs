use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::Deserialize;
use serde_json::json;

use crate::{
    app::App,
    auth::handlers::issue_token_pair,
    database::models::{user_token, user_token_type::UserTokenType},
    token::{generate_secure_token, hash_token},
};

use super::{
    providers::{OauthProfile, OauthProvider},
    state::{constant_time_eq, sign_state_with_nonce, verify_state},
    upsert::{upsert_oauth_user, REGISTRATION_CLOSED},
};

const OAUTH_STATE_COOKIE: &str = "erno_oauth_state";

/// `GET /api/auth/oauth/providers` — which social buttons the app should show.
pub async fn oauth_providers<ExtraConfig>(State(app): State<App<ExtraConfig>>) -> impl IntoResponse
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let list: Vec<&'static str> = OauthProvider::all()
        .iter()
        .filter(|p| is_configured(&app, **p))
        .map(|p| p.as_str())
        .collect();
    Json(json!({ "providers": list }))
}

/// `GET /api/auth/oauth/{provider}/start`
pub async fn oauth_start<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Path(provider): Path<String>,
) -> Response
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let Ok(provider) = provider.parse::<OauthProvider>() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown_provider" })),
        )
            .into_response();
    };
    if !is_configured(&app, provider) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "provider_not_configured" })),
        )
            .into_response();
    }

    let (state, nonce) = sign_state_with_nonce(&app.config.auth.secret, provider);
    let callback = format!(
        "{}/api/auth/oauth/{}/callback",
        app.config.api_url.trim_end_matches('/'),
        provider.as_str()
    );

    let url = match provider {
        OauthProvider::Google => {
            let client_id = app
                .config
                .auth
                .oauth
                .google
                .as_ref()
                .unwrap()
                .client_id
                .clone();
            format!(
                "https://accounts.google.com/o/oauth2/v2/auth?\
                 client_id={client_id}\
                 &redirect_uri={callback}\
                 &response_type=code\
                 &scope=openid%20email%20profile\
                 &state={state}\
                 &access_type=online\
                 &prompt=select_account"
            )
        }
        OauthProvider::Discord => {
            let client_id = app
                .config
                .auth
                .oauth
                .discord
                .as_ref()
                .unwrap()
                .client_id
                .clone();
            format!(
                "https://discord.com/api/oauth2/authorize?\
                 client_id={client_id}\
                 &redirect_uri={callback}\
                 &response_type=code\
                 &scope=identify%20email\
                 &state={state}"
            )
        }
        OauthProvider::Apple => {
            let client_id = app
                .config
                .auth
                .oauth
                .apple
                .as_ref()
                .unwrap()
                .client_id
                .clone();
            format!(
                "https://appleid.apple.com/auth/authorize?\
                 client_id={client_id}\
                 &redirect_uri={callback}\
                 &response_type=code\
                 &response_mode=form_post\
                 &scope=name%20email\
                 &state={state}"
            )
        }
    };

    // URL-encode redirect_uri in authorize URL — callback contains reserved chars.
    let url = url.replace(
        &format!("redirect_uri={callback}"),
        &format!("redirect_uri={}", urlencoding_encode(&callback)),
    );

    // Bind the OAuth state nonce to this browser via an HttpOnly cookie so an
    // attacker cannot initiate a login and feed their callback URL to a victim
    // (login CSRF).
    let mut response = Redirect::temporary(&url).into_response();
    let cookie = build_state_cookie(&nonce, 600, provider, &app.config.api_url);
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, val);
    }
    response
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

/// `GET /api/auth/oauth/{provider}/callback`
pub async fn oauth_callback<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    handle_oauth_callback(app, provider, headers, q).await
}

/// `POST /api/auth/oauth/{provider}/callback` — required for Apple Sign In
/// (`response_mode=form_post` when `name` or `email` scope is requested).
pub async fn oauth_callback_post<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    axum::Form(q): axum::Form<CallbackQuery>,
) -> Response
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    handle_oauth_callback(app, provider, headers, q).await
}

async fn handle_oauth_callback<ExtraConfig>(
    app: App<ExtraConfig>,
    provider: String,
    headers: HeaderMap,
    q: CallbackQuery,
) -> Response
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let parsed_provider = provider.parse::<OauthProvider>().ok();
    let clear_cookie = |mut resp: Response| -> Response {
        if let Some(p) = parsed_provider {
            let expired = build_state_cookie("", 0, p, &app.config.api_url);
            if let Ok(val) = HeaderValue::from_str(&expired) {
                resp.headers_mut().append(header::SET_COOKIE, val);
            }
        }
        resp
    };

    if let Some(err) = q.error {
        return clear_cookie(redirect_app_error(&app, &format!("oauth_error:{err}")));
    }

    let Some(provider) = parsed_provider else {
        return redirect_app_error(&app, "unknown_provider");
    };

    let Some(state_raw) = q.state.as_deref() else {
        return clear_cookie(redirect_app_error(&app, "missing_state"));
    };
    let state = match verify_state(&app.config.auth.secret, state_raw) {
        Ok(s) => s,
        Err(_) => return clear_cookie(redirect_app_error(&app, "invalid_state")),
    };
    if state.provider != provider.as_str() {
        return clear_cookie(redirect_app_error(&app, "state_provider_mismatch"));
    }

    // Verify that the browser completing the callback holds the exact state
    // nonce issued by `/start` (blocks OAuth login CSRF).
    let cookie_nonce = extract_cookie(&headers, OAUTH_STATE_COOKIE);
    if !cookie_nonce.is_some_and(|c| constant_time_eq(c.as_bytes(), state.nonce.as_bytes())) {
        return clear_cookie(redirect_app_error(&app, "invalid_state"));
    }

    let Some(code) = q.code.as_deref() else {
        return clear_cookie(redirect_app_error(&app, "missing_code"));
    };

    let profile = match exchange_code(&app, provider, code).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("OAuth exchange failed for {provider}: {e}");
            return clear_cookie(redirect_app_error(&app, "exchange_failed"));
        }
    };

    let user = match upsert_oauth_user(&app, provider, &profile).await {
        Ok(u) => u,
        Err(e) if e == REGISTRATION_CLOSED => {
            return clear_cookie(redirect_app_error(&app, "registration_closed"));
        }
        Err(e) => {
            tracing::warn!("OAuth upsert failed: {e}");
            return clear_cookie(redirect_app_error(&app, "upsert_failed"));
        }
    };

    // One-time exchange code (short TTL).
    let raw = generate_secure_token(64);
    let expires_at = Utc::now().naive_utc() + chrono::Duration::minutes(5);
    let insert = user_token::ActiveModel {
        user_id: Set(user.id),
        token_type: Set(UserTokenType::OauthExchange),
        token_hash: Set(hash_token(&raw)),
        expires_at: Set(expires_at),
        ..Default::default()
    }
    .insert(&app.db)
    .await;
    if insert.is_err() {
        return clear_cookie(redirect_app_error(&app, "token_issue_failed"));
    }

    let dest = format!(
        "{}/oauth/callback?code={raw}&provider={}",
        app.config.app_url().trim_end_matches('/'),
        provider.as_str()
    );
    clear_cookie(Redirect::temporary(&dest).into_response())
}

fn build_state_cookie(value: &str, max_age: u64, provider: OauthProvider, api_url: &str) -> String {
    let secure = api_url.starts_with("https://");
    // Apple uses cross-site `POST` (`response_mode=form_post`), which requires
    // `SameSite=None; Secure` so browsers send the binding cookie on the POST.
    let same_site = if provider == OauthProvider::Apple && secure {
        "None"
    } else {
        "Lax"
    };
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{OAUTH_STATE_COOKIE}={value}; HttpOnly; Path=/api/auth/oauth; Max-Age={max_age}; SameSite={same_site}{secure_attr}"
    )
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(s) = raw.to_str() else { continue };
        for part in s.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim());
                }
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
pub struct ExchangeBody {
    pub code: String,
}

/// `POST /api/auth/oauth/exchange` — trade one-time code for JWT pair.
pub async fn oauth_exchange<ExtraConfig>(
    State(app): State<App<ExtraConfig>>,
    Json(body): Json<ExchangeBody>,
) -> Response
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let token_hash = hash_token(&body.code);
    let now = Utc::now().naive_utc();

    let row = match user_token::Entity::find()
        .filter(user_token::Column::TokenHash.eq(&token_hash))
        .filter(user_token::Column::TokenType.eq(UserTokenType::OauthExchange))
        .one(&app.db)
        .await
    {
        Ok(Some(r)) if r.expires_at > now => r,
        Ok(Some(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "code_expired" })),
            )
                .into_response()
        }
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid_code" })),
            )
                .into_response()
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    // Atomically consume the one-time code; reject concurrent replay.
    match user_token::Entity::delete_by_id(row.id).exec(&app.db).await {
        Ok(res) if res.rows_affected == 0 => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid_code" })),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Ok(_) => {}
    }

    let user = match crate::database::models::user::Entity::find_by_id(row.user_id)
        .one(&app.db)
        .await
    {
        Ok(Some(u)) => u,
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    match issue_token_pair(&app, &user).await {
        Ok(pair) => (StatusCode::OK, Json(pair)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn is_configured<ExtraConfig>(app: &App<ExtraConfig>, provider: OauthProvider) -> bool {
    let o = &app.config.auth.oauth;
    match provider {
        OauthProvider::Google => o
            .google
            .as_ref()
            .is_some_and(|c| !c.client_id.is_empty() && !c.client_secret.is_empty()),
        OauthProvider::Discord => o
            .discord
            .as_ref()
            .is_some_and(|c| !c.client_id.is_empty() && !c.client_secret.is_empty()),
        OauthProvider::Apple => o.apple.as_ref().is_some_and(|c| {
            !c.client_id.is_empty()
                && !c.team_id.is_empty()
                && !c.key_id.is_empty()
                && !c.private_key_pem.is_empty()
        }),
    }
}

fn redirect_app_error<ExtraConfig>(app: &App<ExtraConfig>, error: &str) -> Response {
    let dest = format!(
        "{}/oauth/callback?error={}",
        app.config.app_url().trim_end_matches('/'),
        urlencoding_encode(error)
    );
    Redirect::temporary(&dest).into_response()
}

fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn exchange_code<ExtraConfig>(
    app: &App<ExtraConfig>,
    provider: OauthProvider,
    code: &str,
) -> Result<OauthProfile, String>
where
    ExtraConfig: Clone + Send + Sync + 'static,
{
    let callback = format!(
        "{}/api/auth/oauth/{}/callback",
        app.config.api_url.trim_end_matches('/'),
        provider.as_str()
    );
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;

    match provider {
        OauthProvider::Google => {
            let cfg = app.config.auth.oauth.google.as_ref().ok_or("no google")?;
            let token_res: serde_json::Value = client
                .post("https://oauth2.googleapis.com/token")
                .form(&[
                    ("code", code),
                    ("client_id", cfg.client_id.as_str()),
                    ("client_secret", cfg.client_secret.as_str()),
                    ("redirect_uri", callback.as_str()),
                    ("grant_type", "authorization_code"),
                ])
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            let access = token_res["access_token"]
                .as_str()
                .ok_or("missing access_token")?;
            let info: serde_json::Value = client
                .get("https://openidconnect.googleapis.com/v1/userinfo")
                .bearer_auth(access)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            Ok(OauthProfile {
                subject: info["sub"].as_str().unwrap_or("").to_string(),
                email: info["email"].as_str().unwrap_or("").to_string(),
                email_verified: info["email_verified"].as_bool().unwrap_or(false),
            })
        }
        OauthProvider::Discord => {
            let cfg = app.config.auth.oauth.discord.as_ref().ok_or("no discord")?;
            let token_res: serde_json::Value = client
                .post("https://discord.com/api/oauth2/token")
                .form(&[
                    ("code", code),
                    ("client_id", cfg.client_id.as_str()),
                    ("client_secret", cfg.client_secret.as_str()),
                    ("redirect_uri", callback.as_str()),
                    ("grant_type", "authorization_code"),
                ])
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            let access = token_res["access_token"]
                .as_str()
                .ok_or("missing access_token")?;
            let info: serde_json::Value = client
                .get("https://discord.com/api/users/@me")
                .bearer_auth(access)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            let email = info["email"].as_str().unwrap_or("").to_string();
            Ok(OauthProfile {
                subject: info["id"].as_str().unwrap_or("").to_string(),
                email,
                email_verified: info["verified"].as_bool().unwrap_or(false),
            })
        }
        OauthProvider::Apple => {
            let cfg = app.config.auth.oauth.apple.as_ref().ok_or("no apple")?;
            let client_secret = apple_client_secret(cfg).map_err(|e| e.to_string())?;
            let token_res: serde_json::Value = client
                .post("https://appleid.apple.com/auth/token")
                .form(&[
                    ("code", code),
                    ("client_id", cfg.client_id.as_str()),
                    ("client_secret", client_secret.as_str()),
                    ("redirect_uri", callback.as_str()),
                    ("grant_type", "authorization_code"),
                ])
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            let id_token = token_res["id_token"].as_str().ok_or("missing id_token")?;
            let profile = verify_apple_id_token(&client, id_token, &cfg.client_id).await?;
            let email = profile
                .get("email")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let sub = profile
                .get("sub")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or("missing sub in apple id_token")?
                .to_string();
            let email_verified = profile
                .get("email_verified")
                .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
                .unwrap_or(false);
            Ok(OauthProfile {
                subject: sub,
                email,
                email_verified,
            })
        }
    }
}

fn apple_client_secret(cfg: &crate::config::AppleOauthConfig) -> Result<String, String> {
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use serde::Serialize;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Serialize)]
    struct Claims {
        iss: String,
        iat: u64,
        exp: u64,
        aud: String,
        sub: String,
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let claims = Claims {
        iss: cfg.team_id.clone(),
        iat: now,
        exp: now + 3600 * 24 * 150, // ~5 months, Apple max 6 months
        aud: "https://appleid.apple.com".into(),
        sub: cfg.client_id.clone(),
    };
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(cfg.key_id.clone());
    let key = EncodingKey::from_ec_pem(cfg.private_key_pem.as_bytes())
        .map_err(|e| format!("apple private key: {e}"))?;
    encode(&header, &claims, &key).map_err(|e| e.to_string())
}

async fn verify_apple_id_token(
    client: &reqwest::Client,
    id_token: &str,
    client_id: &str,
) -> Result<serde_json::Value, String> {
    use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};

    let header = decode_header(id_token).map_err(|e| format!("invalid apple jwt header: {e}"))?;
    let kid = header
        .kid
        .as_deref()
        .ok_or_else(|| "apple id_token missing kid".to_string())?;

    let jwks: JwkSet = client
        .get("https://appleid.apple.com/auth/keys")
        .send()
        .await
        .map_err(|e| format!("apple jwks fetch failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("apple jwks status error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("apple jwks decode failed: {e}"))?;

    let jwk = jwks
        .find(kid)
        .ok_or_else(|| format!("apple jwk not found for kid {kid}"))?;
    let decoding_key = DecodingKey::from_jwk(jwk).map_err(|e| format!("invalid apple jwk: {e}"))?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&["https://appleid.apple.com"]);
    validation.set_audience(&[client_id]);

    let token_data = decode::<serde_json::Value>(id_token, &decoding_key, &validation)
        .map_err(|e| format!("apple id_token verification failed: {e}"))?;
    Ok(token_data.claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::oauth::state::sign_state_with_nonce;
    use crate::database::migrations::Migrator;
    use crate::tests::{no_fixtures, setup_test, test_boot};
    use axum::Router;

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    #[tokio::test]
    async fn callback_rejects_missing_or_mismatched_state_cookie() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let (signed_state, _nonce) =
            sign_state_with_nonce(&t.app().config.auth.secret, OauthProvider::Google);

        // No cookie at all (victim clicked attacker's callback link).
        let res = t
            .server
            .get(&format!(
                "/api/auth/oauth/google/callback?code=fake&state={signed_state}"
            ))
            .await;
        assert_eq!(res.status_code(), StatusCode::TEMPORARY_REDIRECT);
        let location = res.header("location");
        let loc = location.to_str().unwrap();
        assert!(
            loc.contains("error=invalid_state"),
            "expected invalid_state redirect, got {loc}"
        );

        // Wrong nonce cookie.
        let res = t
            .server
            .get(&format!(
                "/api/auth/oauth/google/callback?code=fake&state={signed_state}"
            ))
            .add_header(header::COOKIE, "erno_oauth_state=wrong-nonce")
            .await;
        assert_eq!(res.status_code(), StatusCode::TEMPORARY_REDIRECT);
        let location = res.header("location");
        let loc = location.to_str().unwrap();
        assert!(
            loc.contains("error=invalid_state"),
            "expected invalid_state redirect on mismatched cookie, got {loc}"
        );
    }
}
