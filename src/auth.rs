//! Kinde JWT authentication via JWKS.

use anyhow::{anyhow, Result};
use jsonwebtoken::{decode, decode_header, Validation};
use jwks::Jwks;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::instrument;

/// Expected JWT claims from Kinde access token.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct KindeClaims {
    pub sub: String,
    pub iss: Option<String>,
    pub aud: Option<serde_json::Value>,
    pub exp: Option<u64>,
    pub nbf: Option<u64>,
}

/// Validates Kinde JWTs using JWKS from the Kinde domain.
pub struct KindeValidator {
    jwks_url: String,
    issuer: String,
    audience: Option<String>,
    jwks: Arc<RwLock<Option<Jwks>>>,
}

impl KindeValidator {
    /// Build validator for Kinde domain (e.g. `myapp` for `myapp.kinde.com`).
    pub fn new(kinde_domain: &str, audience: Option<String>) -> Self {
        let domain = kinde_domain.trim_end_matches(".kinde.com");
        let base = format!("https://{}.kinde.com", domain);
        let jwks_url = format!("{}/.well-known/jwks", base);
        let issuer = base;
        Self {
            jwks_url,
            issuer,
            audience,
            jwks: Arc::new(RwLock::new(None)),
        }
    }

    /// Fetch JWKS from Kinde (call periodically or on first use).
    #[instrument(skip(self))]
    pub async fn refresh_jwks(&self) -> Result<()> {
        let jwks = Jwks::from_jwks_url(&self.jwks_url).await?;
        let mut guard = self.jwks.write().await;
        *guard = Some(jwks);
        Ok(())
    }

    /// Ensure JWKS is loaded (refreshes if missing).
    async fn ensure_jwks(&self) -> Result<Jwks> {
        {
            let guard = self.jwks.read().await;
            if let Some(ref j) = *guard {
                return Ok(j.clone());
            }
        }
        self.refresh_jwks().await?;
        let guard = self.jwks.read().await;
        guard
            .clone()
            .ok_or_else(|| anyhow!("JWKS still missing after refresh"))
    }

    /// Validate token and return claims if valid.
    #[instrument(skip(self))]
    pub async fn validate(&self, token: &str) -> Result<KindeClaims> {
        let header = decode_header(token).map_err(|e| anyhow!("invalid JWT header: {}", e))?;
        let kid = header
            .kid
            .as_ref()
            .ok_or_else(|| anyhow!("JWT missing kid"))?;
        if header.alg != jsonwebtoken::Algorithm::RS256 {
            return Err(anyhow!("unsupported alg: {:?}", header.alg));
        }

        let jwks = self.ensure_jwks().await?;
        let jwk = jwks
            .keys
            .get(kid)
            .ok_or_else(|| anyhow!("unknown kid: {}", kid))?;

        let mut validation = Validation::new(header.alg);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.set_issuer(&[&self.issuer]);
        if let Some(ref aud) = self.audience {
            validation.set_audience(&[aud]);
        }

        let data = decode::<KindeClaims>(token, &jwk.decoding_key, &validation)
            .map_err(|e| anyhow!("JWT validation failed: {}", e))?;
        Ok(data.claims)
    }
}

#[derive(Clone)]
struct CachedM2mToken {
    access_token: String,
    expires_at: Instant,
}

#[derive(Deserialize)]
struct M2mTokenResponse {
    access_token: String,
    expires_in: u64,
}

/// Client for the Kinde Management API using OAuth2 M2M (client_credentials) tokens.
pub struct KindeManagementClient {
    base_url: String,
    client_id: String,
    client_secret: String,
    http: reqwest::Client,
    cached_token: Arc<RwLock<Option<CachedM2mToken>>>,
}

impl KindeManagementClient {
    pub fn new(kinde_domain: &str, client_id: String, client_secret: String) -> Self {
        let domain = kinde_domain.trim_end_matches(".kinde.com");
        let base_url = format!("https://{}.kinde.com", domain);
        Self {
            base_url,
            client_id,
            client_secret,
            http: reqwest::Client::new(),
            cached_token: Arc::new(RwLock::new(None)),
        }
    }

    async fn get_m2m_token(&self) -> Result<String> {
        {
            let guard = self.cached_token.read().await;
            if let Some(ref cached) = *guard {
                if Instant::now() < cached.expires_at {
                    return Ok(cached.access_token.clone());
                }
            }
        }

        let token_url = format!("{}/oauth2/token", self.base_url);
        let audience = format!("{}/api", self.base_url);
        let resp = self
            .http
            .post(&token_url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("audience", audience.as_str()),
                ("scope", "delete:users"),
            ])
            .send()
            .await
            .map_err(|e| anyhow!("failed to request Kinde M2M token: {}", e))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Kinde M2M token request failed ({}): {}",
                status,
                body
            ));
        }

        let body = resp
            .text()
            .await
            .map_err(|e| anyhow!("failed to read Kinde M2M token response: {}", e))?;
        let parsed: M2mTokenResponse = serde_json::from_str(&body)
            .map_err(|e| anyhow!("invalid Kinde M2M token response: {}", e))?;

        let ttl = Duration::from_secs(parsed.expires_in.saturating_sub(60));
        let token = parsed.access_token;
        let mut guard = self.cached_token.write().await;
        *guard = Some(CachedM2mToken {
            access_token: token.clone(),
            expires_at: Instant::now() + ttl,
        });
        Ok(token)
    }

    async fn send_delete_user(&self, token: &str, user_id: &str) -> Result<reqwest::Response> {
        let url = format!("{}/api/v1/user", self.base_url);
        self.http
            .delete(&url)
            .query(&[("id", user_id), ("is_delete_profile", "true")])
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| anyhow!("Kinde delete user request failed: {}", e))
    }

    /// Delete a Kinde user and their profile via the Management API.
    #[instrument(skip(self))]
    pub async fn delete_user(&self, user_id: &str) -> Result<()> {
        let token = self.get_m2m_token().await?;
        let mut resp = self.send_delete_user(&token, user_id).await?;

        // If the cached M2M token was rejected, clear it and retry once.
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            {
                let mut guard = self.cached_token.write().await;
                *guard = None;
            }
            let fresh_token = self.get_m2m_token().await?;
            resp = self.send_delete_user(&fresh_token, user_id).await?;
        }

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Kinde delete user failed ({}): {}",
                status,
                body
            ));
        }

        Ok(())
    }
}
