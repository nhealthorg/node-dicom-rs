use bytes::Bytes;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use napi::bindgen_prelude::*;
use napi_derive::napi;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::runtime::Runtime;
use warp::{http::StatusCode, reply::Response, Filter, Rejection, Reply};

use super::wado_manifest::{
  validate_manifest_entry, PostgresManifestDb, SqliteManifestDb,
};
use crate::utils::S3Config;

#[cfg(test)]
use super::wado_manifest::{
  ingest_test_manifest as ingest_sqlite_manifest,
  ingest_test_manifest_for_project as ingest_sqlite_manifest_for_project,
};

lazy_static::lazy_static! {
    static ref WADO_RUNTIME: Runtime = Runtime::new().unwrap();
}

const JWKS_UNKNOWN_KID_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

// Custom error type for warp rejections
#[derive(Debug)]
struct WadoError {
  message: String,
}

impl warp::reject::Reject for WadoError {}

#[derive(Debug)]
struct WadoAuthFailure {
  status: StatusCode,
  message: &'static str,
}

impl warp::reject::Reject for WadoAuthFailure {}

impl WadoAuthFailure {
  fn unauthorized() -> Self {
    Self {
      status: StatusCode::UNAUTHORIZED,
      message: "A valid WADO access token is required",
    }
  }

  fn forbidden() -> Self {
    Self {
      status: StatusCode::FORBIDDEN,
      message: "The token is not authorized for this project",
    }
  }

  fn unavailable() -> Self {
    Self {
      status: StatusCode::SERVICE_UNAVAILABLE,
      message: "WADO authorization keys are temporarily unavailable",
    }
  }
}

/// Storage backend type for WADO-RS
#[napi(string_enum)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WadoStorageType {
  /// Store files on local filesystem
  Filesystem,
  /// Store files in S3-compatible object storage
  S3,
}

/// Media types supported for DICOM retrieval
#[napi(string_enum)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WadoMediaType {
  /// application/dicom - Full DICOM files
  Dicom,
  /// application/dicom+json - DICOM JSON metadata
  DicomJson,
  /// application/dicom+xml - DICOM XML metadata
  DicomXml,
}

/// Pixel data transcoding options
#[napi(string_enum)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WadoTranscoding {
  /// No transcoding - return as stored
  None,
  /// Transcode to JPEG baseline
  JpegBaseline,
  /// Transcode to JPEG 2000
  Jpeg2000,
  /// Transcode to PNG
  Png,
  /// Transcode to uncompressed
  Uncompressed,
}

/// Manifest storage adapter for resolver mode
#[napi(string_enum)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WadoManifestAdapter {
  /// Keep the full manifest in process memory
  Memory,
  /// Persist the full manifest in a local SQLite database
  Sqlite,
  /// Persist the full manifest in a PostgreSQL database
  Postgres,
  /// Disable manifest resolution and use the configured legacy storage layout
  None,
}

/// Manifest storage configuration
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoManifestConfig {
  pub adapter: WadoManifestAdapter,
  pub sqlite_path: Option<String>,
  pub postgres_url: Option<String>,
}

/// Options for ingesting a manifest batch
#[napi(object)]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WadoManifestIngestOptions {
  /// Replace the complete catalog and delete entries absent from this batch
  pub replace_all: Option<bool>,
  /// Project namespace to replace atomically when replaceAll is true.
  pub project_id: Option<String>,
}

/// JWT authorization for project-prefixed WADO endpoints.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoAuthConfig {
  /// HTTPS endpoint returning the trusted JSON Web Key Set.
  pub jwks_url: String,
  /// Exact JWT issuer (`iss`) accepted by this service.
  pub issuer: String,
  /// Exact WADO audience (`aud`) required in access tokens.
  pub audience: String,
  /// Claim containing authorized project IDs as an array of strings; defaults to `projects`.
  pub project_claim: Option<String>,
  /// Claim identifying the token type, for example `token_use`.
  pub token_type_claim: String,
  /// Required value for `tokenTypeClaim`, for example `wado`.
  pub token_type_value: String,
  /// Optional claim containing a required scope.
  pub scope_claim: Option<String>,
  /// Optional scope required for WADO retrieval, such as `dicom.read`.
  pub required_scope: Option<String>,
  /// Asymmetric signing algorithms accepted; defaults to `RS256`.
  pub allowed_algorithms: Option<Vec<WadoJwtAlgorithm>>,
  /// JWKS cache duration in seconds (default: 300).
  pub jwks_cache_seconds: Option<u32>,
  /// JWKS connection/request timeout in seconds (default: 5).
  pub jwks_timeout_seconds: Option<u32>,
  /// Clock skew allowed for `exp` and `nbf` validation in seconds (default: 30).
  pub clock_skew_seconds: Option<u32>,
}

/// Asymmetric JWT signing algorithms supported by WADO authorization.
#[napi(string_enum)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WadoJwtAlgorithm {
  RS256,
  RS384,
  RS512,
  PS256,
  PS384,
  PS512,
  ES256,
  ES384,
}

impl WadoJwtAlgorithm {
  fn algorithm(self) -> Algorithm {
    match self {
      Self::RS256 => Algorithm::RS256,
      Self::RS384 => Algorithm::RS384,
      Self::RS512 => Algorithm::RS512,
      Self::PS256 => Algorithm::PS256,
      Self::PS384 => Algorithm::PS384,
      Self::PS512 => Algorithm::PS512,
      Self::ES256 => Algorithm::ES256,
      Self::ES384 => Algorithm::ES384,
    }
  }

  fn jwk_algorithm(self) -> KeyAlgorithm {
    match self {
      Self::RS256 => KeyAlgorithm::RS256,
      Self::RS384 => KeyAlgorithm::RS384,
      Self::RS512 => KeyAlgorithm::RS512,
      Self::PS256 => KeyAlgorithm::PS256,
      Self::PS384 => KeyAlgorithm::PS384,
      Self::PS512 => KeyAlgorithm::PS512,
      Self::ES256 => KeyAlgorithm::ES256,
      Self::ES384 => KeyAlgorithm::ES384,
    }
  }
}

impl WadoAuthConfig {
  fn algorithms(&self) -> Vec<WadoJwtAlgorithm> {
    self
      .allowed_algorithms
      .clone()
      .filter(|algorithms| !algorithms.is_empty())
      .unwrap_or_else(|| vec![WadoJwtAlgorithm::RS256])
  }

  fn validate(&self) -> std::result::Result<(), &'static str> {
    if self.jwks_url.trim().is_empty()
      || self.issuer.trim().is_empty()
      || self.audience.trim().is_empty()
      || self.token_type_claim.trim().is_empty()
      || self.token_type_value.trim().is_empty()
    {
      return Err("auth requires jwksUrl, issuer, audience, tokenTypeClaim, and tokenTypeValue");
    }
    let url = reqwest::Url::parse(&self.jwks_url).map_err(|_| "auth.jwksUrl must be a valid HTTPS URL")?;
    if url.scheme() != "https" || url.host_str().is_none() {
      return Err("auth.jwksUrl must be a valid HTTPS URL");
    }
    if self.allowed_algorithms.as_ref().is_some_and(Vec::is_empty) {
      return Err("auth.allowedAlgorithms must contain at least one algorithm");
    }
    if self.required_scope.is_some() != self.scope_claim.is_some() {
      return Err("auth.scopeClaim and auth.requiredScope must be configured together");
    }
    if self
      .project_claim
      .as_deref()
      .unwrap_or("projects")
      .trim()
      .is_empty()
    {
      return Err("auth.projectClaim must not be empty");
    }
    Ok(())
  }
}

struct WadoJwksCache {
  keys_by_id: HashMap<String, Option<Jwk>>,
  refreshed_at: Instant,
}

fn should_refresh_jwks(
  cache: Option<&WadoJwksCache>,
  kid: &str,
  cache_seconds: u64,
) -> bool {
  let Some(cache) = cache else {
    return true;
  };
  let age = cache.refreshed_at.elapsed();
  age >= Duration::from_secs(cache_seconds)
    || (!cache.keys_by_id.contains_key(kid) && age >= JWKS_UNKNOWN_KID_REFRESH_INTERVAL)
}

struct WadoJwtVerifier {
  config: WadoAuthConfig,
  algorithms: Vec<WadoJwtAlgorithm>,
  client: reqwest::Client,
  cache: tokio::sync::RwLock<Option<WadoJwksCache>>,
  refresh_lock: tokio::sync::Mutex<()>,
}

impl WadoJwtVerifier {
  fn new(config: WadoAuthConfig) -> std::result::Result<Self, String> {
    config.validate().map_err(str::to_string)?;
    let timeout = Duration::from_secs(u64::from(config.jwks_timeout_seconds.unwrap_or(5).max(1)));
    let client = reqwest::Client::builder()
      .https_only(true)
      .redirect(reqwest::redirect::Policy::none())
      .timeout(timeout)
      .build()
      .map_err(|_| "Could not configure JWKS client".to_string())?;
    Ok(Self {
      algorithms: config.algorithms(),
      config,
      client,
      cache: tokio::sync::RwLock::new(None),
      refresh_lock: tokio::sync::Mutex::new(()),
    })
  }

  async fn refresh(&self) -> std::result::Result<(), WadoAuthFailure> {
    let response = self
      .client
      .get(&self.config.jwks_url)
      .send()
      .await
      .and_then(reqwest::Response::error_for_status)
      .map_err(|_| WadoAuthFailure::unavailable())?;
    if response
      .content_length()
      .is_some_and(|content_length| content_length > 4 * 1024 * 1024)
    {
      return Err(WadoAuthFailure::unavailable());
    }
    let body = response
      .bytes()
      .await
      .map_err(|_| WadoAuthFailure::unavailable())?;
    if body.len() > 4 * 1024 * 1024 {
      return Err(WadoAuthFailure::unavailable());
    }
    let jwks: JwkSet = serde_json::from_slice(&body).map_err(|_| WadoAuthFailure::unavailable())?;
    if jwks.keys.is_empty() {
      return Err(WadoAuthFailure::unavailable());
    }
    let mut keys_by_id = HashMap::new();
    for jwk in jwks.keys {
      if let Some(kid) = jwk.common.key_id.clone() {
        keys_by_id
          .entry(kid)
          .and_modify(|key: &mut Option<Jwk>| *key = None)
          .or_insert(Some(jwk));
      }
    }
    *self.cache.write().await = Some(WadoJwksCache {
      keys_by_id,
      refreshed_at: Instant::now(),
    });
    Ok(())
  }

  async fn key_for(
    &self,
    kid: &str,
    algorithm: WadoJwtAlgorithm,
  ) -> std::result::Result<DecodingKey, WadoAuthFailure> {
    let cache_seconds = u64::from(self.config.jwks_cache_seconds.unwrap_or(300).max(1));
    let must_refresh = should_refresh_jwks(self.cache.read().await.as_ref(), kid, cache_seconds);
    if must_refresh {
      let _refresh_guard = self.refresh_lock.lock().await;
      let still_needs_refresh =
        should_refresh_jwks(self.cache.read().await.as_ref(), kid, cache_seconds);
      if still_needs_refresh {
        self.refresh().await?;
      }
    }

    let cache = self.cache.read().await;
    let jwk = cache
      .as_ref()
      .and_then(|cache| cache.keys_by_id.get(kid))
      .and_then(Option::as_ref)
      .ok_or_else(WadoAuthFailure::unauthorized)?;
    validate_jwk(jwk, algorithm).map_err(|_| WadoAuthFailure::unauthorized())?;
    DecodingKey::from_jwk(jwk).map_err(|_| WadoAuthFailure::unauthorized())
  }

  async fn authorize(
    &self,
    project_id: &str,
    authorization: Option<&str>,
  ) -> std::result::Result<(), WadoAuthFailure> {
    let token = authorization
      .and_then(|header| header.split_once(' '))
      .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && !token.trim().is_empty())
      .map(|(_, token)| token.trim())
      .ok_or_else(WadoAuthFailure::unauthorized)?;
    let header = decode_header(token).map_err(|_| WadoAuthFailure::unauthorized())?;
    let algorithm = self
      .algorithms
      .iter()
      .copied()
      .find(|algorithm| algorithm.algorithm() == header.alg)
      .ok_or_else(WadoAuthFailure::unauthorized)?;
    let kid = header.kid.as_deref().filter(|kid| !kid.is_empty()).ok_or_else(WadoAuthFailure::unauthorized)?;
    let key = self.key_for(kid, algorithm).await?;
    let mut validation = Validation::new(algorithm.algorithm());
    validation.set_issuer(&[self.config.issuer.as_str()]);
    validation.set_audience(&[self.config.audience.as_str()]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.validate_nbf = true;
    validation.leeway = u64::from(self.config.clock_skew_seconds.unwrap_or(30));
    let claims = decode::<Value>(token, &key, &validation)
      .map_err(|_| WadoAuthFailure::unauthorized())?
      .claims;

    self.authorize_claims(&claims, project_id)
  }

  fn authorize_claims(
    &self,
    claims: &Value,
    project_id: &str,
  ) -> std::result::Result<(), WadoAuthFailure> {
    if claims.get(&self.config.token_type_claim).and_then(Value::as_str)
      != Some(self.config.token_type_value.as_str())
    {
      return Err(WadoAuthFailure::unauthorized());
    }
    let project_claim = self.config.project_claim.as_deref().unwrap_or("projects");
    let has_project = match claims.get(project_claim) {
      Some(Value::String(value)) => value == project_id,
      Some(Value::Array(values)) => values.iter().any(|value| value.as_str() == Some(project_id)),
      _ => false,
    };
    if !has_project {
      return Err(WadoAuthFailure::forbidden());
    }
    if let (Some(claim), Some(required_scope)) = (
      self.config.scope_claim.as_deref(),
      self.config.required_scope.as_deref(),
    ) {
      let has_scope = match claims.get(claim) {
        Some(Value::String(value)) => value.split_ascii_whitespace().any(|scope| scope == required_scope),
        Some(Value::Array(values)) => values.iter().any(|value| value.as_str() == Some(required_scope)),
        _ => false,
      };
      if !has_scope {
        return Err(WadoAuthFailure::forbidden());
      }
    }
    Ok(())
  }
}

fn validate_jwk(jwk: &Jwk, algorithm: WadoJwtAlgorithm) -> std::result::Result<(), ()> {
  if jwk.common.public_key_use.as_ref().is_some_and(|usage| *usage != PublicKeyUse::Signature)
    || jwk.common.key_operations.as_ref().is_some_and(|operations| !operations.contains(&KeyOperations::Verify))
    || jwk.common.key_algorithm.is_some_and(|key_algorithm| key_algorithm != algorithm.jwk_algorithm())
  {
    return Err(());
  }
  match (&jwk.algorithm, algorithm) {
    (AlgorithmParameters::RSA(_), WadoJwtAlgorithm::RS256 | WadoJwtAlgorithm::RS384 | WadoJwtAlgorithm::RS512 | WadoJwtAlgorithm::PS256 | WadoJwtAlgorithm::PS384 | WadoJwtAlgorithm::PS512) => Ok(()),
    (AlgorithmParameters::EllipticCurve(params), WadoJwtAlgorithm::ES256) if params.curve == EllipticCurve::P256 => Ok(()),
    (AlgorithmParameters::EllipticCurve(params), WadoJwtAlgorithm::ES384) if params.curve == EllipticCurve::P384 => Ok(()),
    _ => Err(()),
  }
}

fn is_valid_project_id(project_id: &str) -> bool {
  !project_id.is_empty()
    && project_id.len() <= 128
    && project_id
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn validate_tenant_manifest_entries(
  entries: &[WadoManifestEntry],
) -> std::result::Result<(), &'static str> {
  for entry in entries {
    if entry
      .project_id
      .as_deref()
      .map_or(true, |project_id| !is_valid_project_id(project_id))
    {
      return Err("Every manifest entry requires a valid projectId when auth is enabled");
    }
    if entry
      .object
      .version_id
      .as_deref()
      .map_or(true, |version_id| version_id.is_empty())
    {
      return Err("Every manifest entry requires a versionId when auth is enabled");
    }
  }
  Ok(())
}

/// Current manifest catalog counts and ingestion state.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoManifestMetrics {
  pub study_count: f64,
  pub series_count: f64,
  pub instance_count: f64,
  pub ingest_batch_count: f64,
  pub manifest_loaded: bool,
  pub started: bool,
}

/// Current manifest catalog counts for one project.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoProjectManifestMetrics {
  pub project_id: String,
  pub study_count: f64,
  pub series_count: f64,
  pub instance_count: f64,
  pub enabled: bool,
  pub ready: bool,
}

/// WADO process liveness and service readiness.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoHealthStatus {
  pub live: bool,
  pub ready: bool,
  pub manifest_loaded: bool,
  pub started: bool,
}

/// Frame rendering quality for thumbnail/rendered endpoints
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoRenderingOptions {
  /// JPEG quality (1-100, default: 90)
  pub quality: Option<u8>,
  /// Output width in pixels (maintains aspect ratio if only one dimension specified)
  pub width: Option<u32>,
  /// Output height in pixels
  pub height: Option<u32>,
  /// Window center for grayscale images
  pub window_center: Option<f64>,
  /// Window width for grayscale images
  pub window_width: Option<f64>,
}

/// WADO-RS Server Configuration
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoServerConfig {
  /// Storage backend type
  pub storage_type: WadoStorageType,

  /// Base path for filesystem storage (required for Filesystem)
  /// Files should be organized as: {base_path}/{studyUID}/{seriesUID}/{instanceUID}.dcm
  pub base_path: Option<String>,

  /// S3 configuration (required for S3)
  pub s3_config: Option<S3Config>,

  /// Named S3 configurations used by manifest-resolved storage
  pub s3_storages: Option<Vec<WadoS3Storage>>,

  /// Manifest adapter configuration; defaults to Memory when s3Storages is provided
  pub manifest: Option<WadoManifestConfig>,

  /// Enable project-scoped routes and JWT authorization when configured.
  pub auth: Option<WadoAuthConfig>,

  /// Interface address to bind to (default: "0.0.0.0")
  pub bind_address: Option<String>,

  /// Enable metadata endpoint (GET .../metadata)
  pub enable_metadata: Option<bool>,

  /// Enable frame retrieval (GET .../frames/{frameList})
  pub enable_frames: Option<bool>,

  /// Enable rendered endpoint (GET .../rendered)
  pub enable_rendered: Option<bool>,

  /// Enable thumbnail endpoint (GET .../thumbnail)
  pub enable_thumbnail: Option<bool>,

  /// Enable bulkdata retrieval (GET .../bulkdata/{bulkdataUID})
  pub enable_bulkdata: Option<bool>,

  /// Default transcoding for pixel data
  pub default_transcoding: Option<WadoTranscoding>,

  /// Maximum concurrent connections
  pub max_connections: Option<u32>,

  /// Enable CORS (Cross-Origin Resource Sharing) headers
  /// Default: false
  pub enable_cors: Option<bool>,

  /// CORS allowed origins (comma-separated list of origins)
  /// Examples: "http://localhost:3000", "https://example.com,https://app.example.com"
  /// If not specified, allows all origins (*) when CORS is enabled
  pub cors_allowed_origins: Option<String>,

  /// Enable compression (gzip) for responses
  pub enable_compression: Option<bool>,

  /// Default rendering options for thumbnails
  pub thumbnail_options: Option<WadoRenderingOptions>,

  /// Enable verbose logging
  pub verbose: Option<bool>,
}

/// A server-side S3 configuration registered under a stable identifier.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoS3Storage {
  pub storage_id: String,
  pub config: S3Config,
}

/// A manifest entry's trusted S3 object location.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoObjectReference {
  pub storage_id: String,
  pub object_key: String,
  pub version_id: Option<String>,
}

/// Maps standard DICOM UIDs to one trusted server-side object reference.
#[napi(object)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WadoManifestEntry {
  /// Project namespace for this DICOM instance; omitted for legacy single-project manifests.
  pub project_id: Option<String>,
  pub study_instance_uid: String,
  pub series_instance_uid: String,
  pub sop_instance_uid: String,
  pub object: WadoObjectReference,
}

pub(super) type WadoInstanceKey = (String, String, String);
type WadoManifestKey = (String, WadoInstanceKey);

#[derive(Debug, Default, Clone)]
struct WadoManifestIndex {
  instances: HashMap<WadoManifestKey, WadoObjectReference>,
  by_study: HashMap<(String, String), Vec<WadoInstanceKey>>,
  by_series: HashMap<(String, String, String), Vec<WadoInstanceKey>>,
}

impl WadoManifestIndex {
  fn build(entries: Vec<WadoManifestEntry>, storage_ids: &HashSet<String>) -> Result<Self> {
    let mut index = Self::default();
    index
      .ingest(entries, storage_ids, true)
      .map_err(Error::from_reason)?;
    Ok(index)
  }

  fn ingest(
    &mut self,
    entries: Vec<WadoManifestEntry>,
    storage_ids: &HashSet<String>,
    replace_all: bool,
  ) -> std::result::Result<(), String> {
    self.ingest_for_project(entries, storage_ids, replace_all, None)
  }

  fn ingest_for_project(
    &mut self,
    entries: Vec<WadoManifestEntry>,
    storage_ids: &HashSet<String>,
    replace_all: bool,
    replace_project_id: Option<&str>,
  ) -> std::result::Result<(), String> {
    if replace_all {
      if let Some(project_id) = replace_project_id {
        self.instances.retain(|(current_project, _), _| current_project != project_id);
        self.by_study.retain(|(current_project, _), _| current_project != project_id);
        self.by_series.retain(|(current_project, _, _), _| current_project != project_id);
      } else {
        self.instances.clear();
        self.by_study.clear();
        self.by_series.clear();
      }
    }
    let mut batch_keys = HashSet::new();
    for entry in entries {
      validate_manifest_entry(&entry, storage_ids)?;

      let project_id = entry.project_id.unwrap_or_default();
      if replace_project_id.is_some_and(|expected| expected != project_id) {
        return Err("Manifest replacement entries must match projectId".to_string());
      }
      let instance_key = (
        entry.study_instance_uid.clone(),
        entry.series_instance_uid.clone(),
        entry.sop_instance_uid.clone(),
      );
      let key = (project_id.clone(), instance_key.clone());
      if !batch_keys.insert(key.clone()) {
        return Err("Manifest contains duplicate DICOM UID tuples".to_string());
      }

      if !self.instances.contains_key(&key) {
        self
          .by_study
          .entry((project_id.clone(), entry.study_instance_uid.clone()))
          .or_default()
          .push(instance_key.clone());
        self
          .by_series
          .entry((
            project_id,
            entry.study_instance_uid,
            entry.series_instance_uid,
          ))
          .or_default()
          .push(instance_key.clone());
      }
      self.instances.insert(key, entry.object);
    }
    Ok(())
  }

  fn study_instances(&self, study_uid: &str) -> Vec<WadoInstanceKey> {
    self.study_instances_for_project("", study_uid)
  }

  fn series_instances(&self, study_uid: &str, series_uid: &str) -> Vec<WadoInstanceKey> {
    self.series_instances_for_project("", study_uid, series_uid)
  }

  fn get_for_project(&self, project_id: &str, key: &WadoInstanceKey) -> Option<WadoObjectReference> {
    self
      .instances
      .get(&(project_id.to_string(), key.clone()))
      .cloned()
  }

  fn study_instances_for_project(&self, project_id: &str, study_uid: &str) -> Vec<WadoInstanceKey> {
    self
      .by_study
      .get(&(project_id.to_string(), study_uid.to_string()))
      .cloned()
      .unwrap_or_default()
  }

  fn series_instances_for_project(
    &self,
    project_id: &str,
    study_uid: &str,
    series_uid: &str,
  ) -> Vec<WadoInstanceKey> {
    self
      .by_series
      .get(&(
        project_id.to_string(),
        study_uid.to_string(),
        series_uid.to_string(),
      ))
      .cloned()
      .unwrap_or_default()
  }

  fn metrics_for_project(&self, project_id: &str) -> (f64, f64, f64) {
    (
      self
        .by_study
        .keys()
        .filter(|(current_project, _)| current_project == project_id)
        .count() as f64,
      self
        .by_series
        .keys()
        .filter(|(current_project, _, _)| current_project == project_id)
        .count() as f64,
      self
        .instances
        .keys()
        .filter(|(current_project, _)| current_project == project_id)
        .count() as f64,
    )
  }
}

#[derive(Clone)]
enum WadoManifestStore {
  Disabled,
  Memory(Arc<RwLock<Arc<WadoManifestIndex>>>),
  Sqlite(Arc<SqliteManifestDb>),
  Postgres(Arc<PostgresManifestDb>),
}

#[derive(Clone)]
enum WadoManifestSnapshot {
  Disabled,
  Memory(Arc<WadoManifestIndex>),
  Sqlite(Arc<SqliteManifestDb>),
  Postgres(Arc<PostgresManifestDb>),
}

impl WadoManifestStore {
  fn snapshot(&self) -> WadoManifestSnapshot {
    match self {
      Self::Disabled => WadoManifestSnapshot::Disabled,
      Self::Memory(index) => WadoManifestSnapshot::Memory(
        index
          .read()
          .unwrap_or_else(std::sync::PoisonError::into_inner)
          .clone(),
      ),
      Self::Sqlite(connection) => WadoManifestSnapshot::Sqlite(connection.clone()),
      Self::Postgres(database) => WadoManifestSnapshot::Postgres(database.clone()),
    }
  }
}

impl WadoManifestSnapshot {
  async fn metrics(&self) -> std::result::Result<(f64, f64, f64), String> {
    match self {
      Self::Disabled => Ok((0.0, 0.0, 0.0)),
      Self::Memory(index) => Ok((
        index.by_study.len() as f64,
        index.by_series.len() as f64,
        index.instances.len() as f64,
      )),
      Self::Sqlite(database) => database.metrics().await,
      Self::Postgres(database) => database.metrics().await,
    }
  }

  async fn metrics_for_project(
    &self,
    project_id: &str,
  ) -> std::result::Result<(f64, f64, f64), String> {
    match self {
      Self::Disabled => Ok((0.0, 0.0, 0.0)),
      Self::Memory(index) => Ok(index.metrics_for_project(project_id)),
      Self::Sqlite(database) => database.metrics_for_project(project_id).await,
      Self::Postgres(database) => database.metrics_for_project(project_id).await,
    }
  }

  async fn get(
    &self,
    project_id: String,
    key: WadoInstanceKey,
  ) -> std::result::Result<Option<WadoObjectReference>, String> {
    match self {
      Self::Disabled => Err("Manifest resolver is disabled".to_string()),
      Self::Memory(index) => Ok(index.get_for_project(&project_id, &key)),
      Self::Sqlite(database) => database.get(project_id, key).await,
      Self::Postgres(database) => database.get(project_id, key).await,
    }
  }

  async fn study_instances(
    &self,
    project_id: String,
    study_uid: String,
  ) -> std::result::Result<Vec<WadoInstanceKey>, String> {
    match self {
      Self::Disabled => Err("Manifest resolver is disabled".to_string()),
      Self::Memory(index) => Ok(index.study_instances_for_project(&project_id, &study_uid)),
      Self::Sqlite(database) => database.study_instances(project_id, study_uid).await,
      Self::Postgres(database) => database.study_instances(project_id, study_uid).await,
    }
  }

  async fn series_instances(
    &self,
    project_id: String,
    study_uid: String,
    series_uid: String,
  ) -> std::result::Result<Vec<WadoInstanceKey>, String> {
    match self {
      Self::Disabled => Err("Manifest resolver is disabled".to_string()),
      Self::Memory(index) => Ok(index.series_instances_for_project(&project_id, &study_uid, &series_uid)),
      Self::Sqlite(database) => database.series_instances(project_id, study_uid, series_uid).await,
      Self::Postgres(database) => database.series_instances(project_id, study_uid, series_uid).await,
    }
  }
}

struct WadoRuntimeConfig {
  settings: Arc<WadoServerConfig>,
  storage_buckets: Arc<HashMap<String, s3::bucket::Bucket>>,
  manifest_store: WadoManifestStore,
  auth_verifier: Option<Arc<WadoJwtVerifier>>,
  disabled_projects: Arc<RwLock<HashSet<String>>>,
}

impl WadoRuntimeConfig {
  fn snapshot(&self) -> Arc<WadoRequestConfig> {
    self.snapshot_for_project(String::new())
  }

  fn snapshot_for_project(&self, project_id: String) -> Arc<WadoRequestConfig> {
    Arc::new(WadoRequestConfig {
      settings: self.settings.clone(),
      storage_buckets: self.storage_buckets.clone(),
      manifest: self.manifest_store.snapshot(),
      project_id,
    })
  }

  async fn snapshot_for_request(
    &self,
    project_id: Option<String>,
    authorization: Option<String>,
  ) -> std::result::Result<Arc<WadoRequestConfig>, Rejection> {
    match (&self.auth_verifier, project_id) {
      (Some(verifier), Some(project_id)) => {
        if !is_valid_project_id(&project_id) {
          return Err(warp::reject::not_found());
        }
        verifier
          .authorize(&project_id, authorization.as_deref())
          .await
          .map_err(warp::reject::custom)?;
        if self
          .disabled_projects
          .read()
          .map(|disabled| disabled.contains(&project_id))
          .unwrap_or(true)
        {
          return Err(warp::reject::not_found());
        }
        Ok(self.snapshot_for_project(project_id))
      }
      (Some(_), None) => Err(warp::reject::custom(WadoAuthFailure::unauthorized())),
      (None, Some(_)) => Err(warp::reject::not_found()),
      (None, None) => Ok(self.snapshot()),
    }
  }
}

fn request_config_filter(
  config: Arc<WadoRuntimeConfig>,
) -> impl Filter<Extract = (Arc<WadoRequestConfig>,), Error = Rejection> + Clone {
  warp::path("wado")
    .and(warp::path::param::<String>())
    .map(Some)
    .or(warp::any().map(|| None))
    .unify()
    .and(warp::header::optional::<String>("authorization"))
    .and_then(move |project_id, authorization| {
      let config = config.clone();
      async move {
        config
          .snapshot_for_request(project_id, authorization)
          .await
      }
    })
}

fn retrieve_instance_metadata_route(
  config: Arc<WadoRuntimeConfig>,
) -> impl Filter<Extract = (Response,), Error = Rejection> + Clone {
  request_config_filter(config)
    .and(warp::path!("studies" / String / "series" / String / "instances" / String / "metadata"))
    .and(warp::get())
    .and_then(
      |config: Arc<WadoRequestConfig>,
       study_uid: String,
       series_uid: String,
       instance_uid: String| async move {
        if !config.enable_metadata.unwrap_or(true) {
          return Err(warp::reject::not_found());
        }
        retrieve_instance_metadata_handler(study_uid, series_uid, instance_uid, config).await
      },
    )
}

struct WadoRequestConfig {
  settings: Arc<WadoServerConfig>,
  storage_buckets: Arc<HashMap<String, s3::bucket::Bucket>>,
  manifest: WadoManifestSnapshot,
  project_id: String,
}

impl Deref for WadoRequestConfig {
  type Target = WadoServerConfig;

  fn deref(&self) -> &Self::Target {
    &self.settings
  }
}

impl Deref for WadoRuntimeConfig {
  type Target = WadoServerConfig;

  fn deref(&self) -> &Self::Target {
    &self.settings
  }
}

/// WADO-RS Server
#[napi]
pub struct WadoServer {
  port: u16,
  bind_address: IpAddr,
  config: WadoServerConfig,
  manifest_loaded: AtomicBool,
  ingest_batch_count: AtomicU64,
  started: AtomicBool,
  manifest_ingest_lock: tokio::sync::Mutex<()>,
  disabled_projects: Arc<RwLock<HashSet<String>>>,
  storage_ids: HashSet<String>,
  s3_buckets: Arc<HashMap<String, s3::bucket::Bucket>>,
  manifest_store: WadoManifestStore,
  shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

#[napi]
impl WadoServer {
  #[napi(constructor)]
  pub fn new(port: u16, config: WadoServerConfig) -> Result<Self> {
    let bind_address = config
      .bind_address
      .as_deref()
      .unwrap_or("0.0.0.0")
      .parse::<IpAddr>()
      .map_err(|_| Error::from_reason("bindAddress must be an IPv4 or IPv6 address"))?;

    let has_storages = config
      .s3_storages
      .as_ref()
      .is_some_and(|storages| !storages.is_empty());
    let manifest_adapter = config
      .manifest
      .as_ref()
      .map(|manifest| manifest.adapter)
      .unwrap_or(if has_storages {
        WadoManifestAdapter::Memory
      } else {
        WadoManifestAdapter::None
      });
    let sqlite_path = config
      .manifest
      .as_ref()
      .and_then(|manifest| manifest.sqlite_path.as_deref())
      .filter(|path| !path.trim().is_empty());
    let postgres_url = config
      .manifest
      .as_ref()
      .and_then(|manifest| manifest.postgres_url.as_deref())
      .filter(|url| !url.trim().is_empty());
    let resolver_enabled = manifest_adapter != WadoManifestAdapter::None;
    if let Some(auth) = &config.auth {
      auth.validate().map_err(Error::from_reason)?;
      if config.storage_type != WadoStorageType::S3 || !resolver_enabled || !has_storages {
        return Err(Error::from_reason(
          "auth requires S3 storage with a manifest adapter and non-empty s3Storages",
        ));
      }
      if config.enable_cors.unwrap_or(false) {
        let origins = config
          .cors_allowed_origins
          .as_deref()
          .unwrap_or_default()
          .split(',')
          .map(str::trim)
          .filter(|origin| !origin.is_empty())
          .collect::<Vec<_>>();
        if origins.is_empty() || origins.iter().any(|origin| *origin == "*") {
          return Err(Error::from_reason(
            "authenticated WADO CORS requires explicit corsAllowedOrigins without wildcards",
          ));
        }
      }
    }

    match manifest_adapter {
      WadoManifestAdapter::None => {
        if has_storages || sqlite_path.is_some() || postgres_url.is_some() {
          return Err(Error::from_reason(
            "manifest.adapter None cannot be combined with s3Storages or database settings",
          ));
        }
      }
      WadoManifestAdapter::Memory => {
        if !has_storages {
          return Err(Error::from_reason(
            "manifest.adapter Memory requires non-empty s3Storages",
          ));
        }
        if sqlite_path.is_some() || postgres_url.is_some() {
          return Err(Error::from_reason(
            "manifest database settings must match the selected adapter",
          ));
        }
      }
      WadoManifestAdapter::Sqlite => {
        if !has_storages {
          return Err(Error::from_reason(
            "manifest.adapter Sqlite requires non-empty s3Storages",
          ));
        }
        if sqlite_path.is_none() {
          return Err(Error::from_reason(
            "manifest.sqlitePath is required with manifest.adapter Sqlite",
          ));
        }
        if postgres_url.is_some() {
          return Err(Error::from_reason(
            "manifest.postgresUrl is only valid with manifest.adapter Postgres",
          ));
        }
      }
      WadoManifestAdapter::Postgres => {
        if !has_storages {
          return Err(Error::from_reason(
            "manifest.adapter Postgres requires non-empty s3Storages",
          ));
        }
        if postgres_url.is_none() {
          return Err(Error::from_reason(
            "manifest.postgresUrl is required with manifest.adapter Postgres",
          ));
        }
        if sqlite_path.is_some() {
          return Err(Error::from_reason(
            "manifest.sqlitePath is only valid with manifest.adapter Sqlite",
          ));
        }
      }
    }

    // Validate configuration
    match config.storage_type {
      WadoStorageType::Filesystem => {
        if resolver_enabled {
          return Err(Error::from_reason(
            "s3Storages can only be used with S3 storage",
          ));
        }
        if config.base_path.is_none() {
          return Err(Error::from_reason(
            "base_path is required for Filesystem storage",
          ));
        }
      }
      WadoStorageType::S3 => {
        if !resolver_enabled && config.s3_config.is_none() {
          return Err(Error::from_reason(
            "s3Config or non-empty s3Storages is required for S3 storage",
          ));
        }
      }
    }

    let mut storage_ids = HashSet::new();
    let mut s3_buckets = HashMap::new();
    if let Some(storages) = &config.s3_storages {
      for storage in storages {
        if storage.storage_id.is_empty() || !storage_ids.insert(storage.storage_id.clone()) {
          return Err(Error::from_reason(
            "s3Storages IDs must be unique and non-empty",
          ));
        }
        s3_buckets.insert(
          storage.storage_id.clone(),
          crate::utils::s3::build_s3_bucket(&storage.config),
        );
      }
    }

    let manifest_store = match manifest_adapter {
      WadoManifestAdapter::None => WadoManifestStore::Disabled,
      WadoManifestAdapter::Memory => WadoManifestStore::Memory(Arc::new(RwLock::new(Arc::new(
        WadoManifestIndex::default(),
      )))),
      WadoManifestAdapter::Sqlite => {
        let path = sqlite_path.unwrap();
        let database = SqliteManifestDb::open(path).map_err(Error::from_reason)?;
        WadoManifestStore::Sqlite(Arc::new(database))
      }
      WadoManifestAdapter::Postgres => {
        let database = PostgresManifestDb::connect_lazy(postgres_url.unwrap())
          .map_err(Error::from_reason)?;
        WadoManifestStore::Postgres(Arc::new(database))
      }
    };

    Ok(Self {
      port,
      bind_address,
      config,
      manifest_loaded: AtomicBool::new(!resolver_enabled),
      ingest_batch_count: AtomicU64::new(0),
      started: AtomicBool::new(false),
      manifest_ingest_lock: tokio::sync::Mutex::new(()),
      disabled_projects: Arc::new(RwLock::new(HashSet::new())),
      storage_ids,
      s3_buckets: Arc::new(s3_buckets),
      manifest_store,
      shutdown_tx: None,
    })
  }

  /// Upsert a manifest batch; pass replaceAll to replace the catalog before start.
  #[napi]
  pub async fn ingest_manifest(
    &self,
    entries: Vec<WadoManifestEntry>,
    options: Option<WadoManifestIngestOptions>,
  ) -> Result<()> {
    let _ingest_guard = self.manifest_ingest_lock.lock().await;
    if matches!(self.manifest_store, WadoManifestStore::Disabled) {
      return Err(Error::from_reason("Manifest mode is disabled"));
    }
    if self.config.auth.is_some() {
      validate_tenant_manifest_entries(&entries).map_err(Error::from_reason)?;
    }
    let options = options.unwrap_or_default();
    let replace_all = options.replace_all.unwrap_or(false);
    let replace_project_id = options.project_id;
    if replace_all && self.config.auth.is_some() && replace_project_id.is_none() {
      return Err(Error::from_reason(
        "options.projectId is required for replaceAll when auth is enabled",
      ));
    }
    if replace_project_id
      .as_deref()
      .is_some_and(|project_id| project_id.is_empty())
    {
      return Err(Error::from_reason("options.projectId must not be empty"));
    }
    if !replace_all && replace_project_id.is_some() {
      return Err(Error::from_reason("options.projectId requires replaceAll"));
    }
    if let Some(expected_project_id) = replace_project_id.as_deref() {
      if entries.iter().any(|entry| {
        entry.project_id.as_deref() != Some(expected_project_id)
      }) {
        return Err(Error::from_reason(
          "Every replacement entry must match options.projectId",
        ));
      }
    }
    if replace_all && self.started.load(Ordering::Acquire) {
      return Err(Error::from_reason(
        "Full manifest sync is only allowed before start; runtime ingestion is incremental",
      ));
    }

    match &self.manifest_store {
      WadoManifestStore::Disabled => {
        return Err(Error::from_reason("Manifest mode is disabled"));
      }
      WadoManifestStore::Memory(index) => {
        let current = index
          .read()
          .unwrap_or_else(std::sync::PoisonError::into_inner)
          .clone();
        let mut replacement = (*current).clone();
        replacement
          .ingest_for_project(
            entries,
            &self.storage_ids,
            replace_all,
            replace_project_id.as_deref(),
          )
          .map_err(Error::from_reason)?;
        let mut current = index
          .write()
          .map_err(|_| Error::from_reason("Manifest lock is unavailable"))?;
        *current = Arc::new(replacement);
      }
      WadoManifestStore::Sqlite(connection) => {
        let connection = connection.clone();
        let storage_ids = self.storage_ids.clone();
        let replace_project_id = replace_project_id.clone();
        tokio::task::spawn_blocking(move || {
          connection.ingest(
            entries,
            &storage_ids,
            replace_all,
            replace_project_id.as_deref(),
          )
        })
        .await
        .map_err(|_| Error::from_reason("Manifest database task failed"))?
        .map_err(Error::from_reason)?;
      }
      WadoManifestStore::Postgres(database) => {
        database
          .ingest(
          entries,
          &self.storage_ids,
          replace_all,
          replace_project_id.as_deref(),
          )
          .await
          .map_err(Error::from_reason)?;
      }
    }
    self.manifest_loaded.store(true, Ordering::Release);
    self.ingest_batch_count.fetch_add(1, Ordering::Release);
    Ok(())
  }

  /// Get current manifest counts and ingestion state.
  #[napi]
  pub async fn get_manifest_metrics(&self) -> Result<WadoManifestMetrics> {
    let _ingest_guard = self.manifest_ingest_lock.lock().await;
    let manifest_loaded = self.manifest_loaded.load(Ordering::Acquire);
    let (study_count, series_count, instance_count) = if manifest_loaded {
      self
        .manifest_store
        .snapshot()
        .metrics()
        .await
        .map_err(Error::from_reason)?
    } else {
      (0.0, 0.0, 0.0)
    };

    Ok(WadoManifestMetrics {
      study_count,
      series_count,
      instance_count,
      ingest_batch_count: self.ingest_batch_count.load(Ordering::Acquire) as f64,
      manifest_loaded,
      started: self.started.load(Ordering::Acquire),
    })
  }

  /// Get current manifest counts for one project.
  #[napi]
  pub async fn get_project_manifest_metrics(
    &self,
    project_id: String,
  ) -> Result<WadoProjectManifestMetrics> {
    if !is_valid_project_id(&project_id) {
      return Err(Error::from_reason("projectId must be a valid project identifier"));
    }
    let _ingest_guard = self.manifest_ingest_lock.lock().await;
    let (study_count, series_count, instance_count) = if self.manifest_loaded.load(Ordering::Acquire) {
      self
        .manifest_store
        .snapshot()
        .metrics_for_project(&project_id)
        .await
        .map_err(Error::from_reason)?
    } else {
      (0.0, 0.0, 0.0)
    };
    let enabled = self
      .disabled_projects
      .read()
      .map(|disabled| !disabled.contains(&project_id))
      .unwrap_or(false);
    let ready = enabled
      && self.manifest_loaded.load(Ordering::Acquire)
      && self.started.load(Ordering::Acquire)
      && instance_count > 0.0;

    Ok(WadoProjectManifestMetrics {
      project_id,
      study_count,
      series_count,
      instance_count,
      enabled,
      ready,
    })
  }

  /// Enable or disable new WADO requests for one project.
  #[napi]
  pub fn set_project_enabled(&self, project_id: String, enabled: bool) -> Result<()> {
    if !is_valid_project_id(&project_id) {
      return Err(Error::from_reason("projectId must be a valid project identifier"));
    }
    let mut disabled = self
      .disabled_projects
      .write()
      .map_err(|_| Error::from_reason("Project status is unavailable"))?;
    if enabled {
      disabled.remove(&project_id);
    } else {
      disabled.insert(project_id);
    }
    Ok(())
  }

  /// Get process liveness and WADO service readiness.
  #[napi]
  pub fn get_health_status(&self) -> WadoHealthStatus {
    let manifest_loaded = self.manifest_loaded.load(Ordering::Acquire);
    let started = self.started.load(Ordering::Acquire);
    WadoHealthStatus {
      live: true,
      ready: manifest_loaded && started,
      manifest_loaded,
      started,
    }
  }

  /// Start the WADO-RS server
  #[napi]
  pub fn start(&mut self) -> Result<()> {
    if !self.manifest_loaded.load(Ordering::Acquire) {
      return Err(Error::from_reason(
        "ingestManifest() must succeed before start",
      ));
    }
    let auth_verifier = self
      .config
      .auth
      .clone()
      .map(WadoJwtVerifier::new)
      .transpose()
      .map_err(Error::from_reason)?
      .map(Arc::new);
    if let Some(verifier) = &auth_verifier {
      WADO_RUNTIME
        .block_on(verifier.refresh())
        .map_err(|_| Error::from_reason("Could not load WADO authorization keys"))?;
    }

    let settings = Arc::new(self.config.clone());
    let config = Arc::new(WadoRuntimeConfig {
      settings,
      storage_buckets: self.s3_buckets.clone(),
      manifest_store: self.manifest_store.clone(),
      auth_verifier,
      disabled_projects: self.disabled_projects.clone(),
    });
    let port = self.port;
    let bind_address = self.bind_address;
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();

    let handle = WADO_RUNTIME.spawn(async move {
      // CORS handling
      let cors = if config.enable_cors.unwrap_or(false) {
        let mut cors_builder = warp::cors()
          .allow_methods(vec!["GET", "OPTIONS"])
          .allow_headers(vec!["Content-Type", "Accept", "Authorization"]);

        if let Some(origins) = &config.cors_allowed_origins {
          // Parse comma-separated origins
          for origin in origins.split(',').map(|s| s.trim()) {
            if config.verbose.unwrap_or(false) {
              println!("CORS: Adding allowed origin: {}", origin);
            }
            cors_builder = cors_builder.allow_origin(origin);
          }
          if config.verbose.unwrap_or(false) {
            println!("CORS enabled: {} origin(s)", origins.split(',').count());
          }
        } else {
          cors_builder = cors_builder.allow_any_origin();
          if config.verbose.unwrap_or(false) {
            println!("CORS enabled: * (all origins)");
          }
        }
        cors_builder
      } else {
        if config.verbose.unwrap_or(false) {
          println!("CORS disabled");
        }
        warp::cors()
      };

      // ================================================================
      // Route 1: Retrieve Study - GET /studies/{studyUID}
      // ================================================================
      let retrieve_study = request_config_filter(config.clone())
        .and(warp::path!("studies" / String))
        .and(warp::get())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>, study_uid: String, accept: Option<String>| async move {
            retrieve_study_handler(study_uid, accept, config).await
          },
        );

      // ================================================================
      // Route 2: Retrieve Series - GET /studies/{studyUID}/series/{seriesUID}
      // ================================================================
      let retrieve_series = request_config_filter(config.clone())
        .and(warp::path!("studies" / String / "series" / String))
        .and(warp::get())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                accept: Option<String>| async move {
            retrieve_series_handler(study_uid, series_uid, accept, config).await
          },
        );

      // ================================================================
      // Route 3: Retrieve Instance - GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}
      // ================================================================
      let retrieve_instance = request_config_filter(config.clone())
        .and(warp::path!("studies" / String / "series" / String / "instances" / String))
        .and(warp::get())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                instance_uid: String,
                accept: Option<String>| async move {
            retrieve_instance_handler(study_uid, series_uid, instance_uid, accept, config).await
          },
        );

      // ================================================================
      // Route 4: Retrieve Metadata (Study) - GET /studies/{studyUID}/metadata
      // ================================================================
      let retrieve_study_metadata = request_config_filter(config.clone())
        .and(warp::path!("studies" / String / "metadata"))
        .and(warp::get())
        .and_then(move |config: Arc<WadoRequestConfig>, study_uid: String| async move {
          if !config.enable_metadata.unwrap_or(true) {
            return Err(warp::reject::not_found());
          }
          retrieve_study_metadata_handler(study_uid, config).await
        });

      // ================================================================
      // Route 5: Retrieve Metadata (Series) - GET /studies/{studyUID}/series/{seriesUID}/metadata
      // ================================================================
      let retrieve_series_metadata = request_config_filter(config.clone())
        .and(warp::path!("studies" / String / "series" / String / "metadata"))
        .and(warp::get())
        .and_then(
          move |config: Arc<WadoRequestConfig>, study_uid: String, series_uid: String| async move {
            if !config.enable_metadata.unwrap_or(true) {
              return Err(warp::reject::not_found());
            }
            retrieve_series_metadata_handler(study_uid, series_uid, config).await
          },
        );

      // ================================================================
      // Route 6: Retrieve Instance Metadata - GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/metadata
      // ================================================================
      let retrieve_instance_metadata = retrieve_instance_metadata_route(config.clone());

      // ================================================================
      // Route 7: Retrieve Frames - GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/frames/{frameList}
      // ================================================================
      let retrieve_frames = request_config_filter(config.clone())
        .and(warp::path!(
          "studies" / String / "series" / String / "instances" / String / "frames" / String
        ))
        .and(warp::get())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                instance_uid: String,
                frame_list: String,
                accept: Option<String>| async move {
            if !config.enable_frames.unwrap_or(true) {
              return Err(warp::reject::not_found());
            }
            retrieve_frames_handler(
              study_uid,
              series_uid,
              instance_uid,
              frame_list,
              accept,
              config,
            )
            .await
          },
        );

      // ================================================================
      // Route 8: Retrieve Bulkdata - GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/bulkdata/{attributePath}
      // ================================================================
      let retrieve_bulkdata = request_config_filter(config.clone())
        .and(warp::path!(
          "studies" / String / "series" / String / "instances" / String / "bulkdata" / String
        ))
        .and(warp::get())
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                instance_uid: String,
                attribute_path: String| async move {
            if !config.enable_bulkdata.unwrap_or(false) {
              return Err(warp::reject::not_found());
            }
            retrieve_bulkdata_handler(study_uid, series_uid, instance_uid, attribute_path, config)
              .await
          },
        );

      // ================================================================
      // Route 9: Retrieve Rendered - GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/rendered
      // ================================================================
      let retrieve_rendered = request_config_filter(config.clone())
        .and(warp::path!("studies" / String / "series" / String / "instances" / String / "rendered"))
        .and(warp::get())
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                instance_uid: String,
                params: std::collections::HashMap<String, String>,
                accept: Option<String>| async move {
            if !config.enable_rendered.unwrap_or(false) {
              return Err(warp::reject::not_found());
            }
            retrieve_rendered_handler(
              study_uid,
              series_uid,
              instance_uid,
              None,
              params,
              accept,
              config,
            )
            .await
          },
        );

      let retrieve_frame_rendered = request_config_filter(config.clone())
        .and(warp::path!(
          "studies" / String / "series" / String / "instances" / String / "frames" / String / "rendered"
        ))
        .and(warp::get())
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                instance_uid: String,
                frame: String,
                params: std::collections::HashMap<String, String>,
                accept: Option<String>| async move {
            if !config.enable_rendered.unwrap_or(false) {
              return Err(warp::reject::not_found());
            }
            retrieve_rendered_handler(
              study_uid,
              series_uid,
              instance_uid,
              Some(frame),
              params,
              accept,
              config,
            )
            .await
          },
        );

      // ================================================================
      // Route 10: Retrieve Thumbnail - GET /studies/{studyUID}/series/{seriesUID}/instances/{instanceUID}/thumbnail
      // ================================================================
      let retrieve_thumbnail = request_config_filter(config.clone())
        .and(warp::path!("studies" / String / "series" / String / "instances" / String / "thumbnail"))
        .and(warp::get())
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .and(warp::header::optional::<String>("accept"))
        .and_then(
          move |config: Arc<WadoRequestConfig>,
                study_uid: String,
                series_uid: String,
                instance_uid: String,
                params: std::collections::HashMap<String, String>,
                accept: Option<String>| async move {
            if !config.enable_thumbnail.unwrap_or(false) {
              return Err(warp::reject::not_found());
            }
            retrieve_thumbnail_handler(study_uid, series_uid, instance_uid, params, accept, config)
              .await
          },
        );

      // Combine all routes
      let routes = retrieve_study
        .or(retrieve_series)
        .or(retrieve_instance)
        .or(retrieve_study_metadata)
        .or(retrieve_series_metadata)
        .or(retrieve_instance_metadata)
        .or(retrieve_frames)
        .or(retrieve_bulkdata)
        .or(retrieve_rendered)
        .or(retrieve_frame_rendered)
        .or(retrieve_thumbnail)
        .with(cors)
        .recover(handle_rejection);

      let bound = warp::serve(routes).bind((bind_address, port)).await;
      let _ = ready_tx.send(());

      if config.verbose.unwrap_or(false) {
        println!("WADO-RS server started on port {}", port);
      }

      bound
        .graceful(async {
          shutdown_rx.await.ok();
        })
        .run()
        .await;
    });

      if ready_rx.recv_timeout(Duration::from_secs(5)).is_err() {
        handle.abort();
        return Err(Error::from_reason("WADO server failed to bind"));
      }

    self.started.store(true, Ordering::Release);

    self.shutdown_tx = Some(shutdown_tx);

    Ok(())
  }

  /// Stop the WADO-RS server
  #[napi]
  pub fn stop(&mut self) -> Result<()> {
    if let Some(tx) = self.shutdown_tx.take() {
      let _ = tx.send(());
    }
    self.started.store(false, Ordering::Release);
    if self.config.verbose.unwrap_or(false) {
      println!("WADO-RS server stopped");
    }
    Ok(())
  }
}

// ============================================================================
// Storage Backend Functions
// ============================================================================

async fn load_dicom_file(
  study_uid: &str,
  series_uid: &str,
  instance_uid: &str,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Vec<u8>, String> {
  if !matches!(&config.manifest, WadoManifestSnapshot::Disabled) {
    let lookup_started = Instant::now();
    let key = (
      study_uid.to_string(),
      series_uid.to_string(),
      instance_uid.to_string(),
    );
    let object = config
      .manifest
      .get(config.project_id.clone(), key)
      .await?
      .ok_or_else(|| "DICOM instance not found".to_string())?;
    let bucket = config
      .storage_buckets
      .get(&object.storage_id)
      .ok_or_else(|| "DICOM instance not found".to_string())?;

    if config.verbose.unwrap_or(false) {
      println!(
        "WADO_METRIC stage=manifest_lookup duration_us={}",
        lookup_started.elapsed().as_micros()
      );
    }

    let s3_started = Instant::now();
    let result = crate::utils::s3::s3_get_object_at_version(
      bucket,
      &object.object_key,
      object.version_id.as_deref(),
    )
    .await;
    if config.verbose.unwrap_or(false) {
      println!(
        "WADO_METRIC stage=s3_get duration_us={}",
        s3_started.elapsed().as_micros()
      );
    }
    return result.map_err(|_| "DICOM instance not found or storage unavailable".to_string());
  }

  match config.storage_type {
    WadoStorageType::Filesystem => {
      let base_path = config
        .base_path
        .as_ref()
        .ok_or_else(|| "Base path not configured for filesystem storage".to_string())?;

      let file_path = format!(
        "{}/{}/{}/{}.dcm",
        base_path, study_uid, series_uid, instance_uid
      );

      if config.verbose.unwrap_or(false) {
        println!("Loading DICOM file: {}", file_path);
      }

      let mut file = File::open(&file_path)
        .await
        .map_err(|e| format!("Failed to open file {}: {}", file_path, e))?;

      let mut buffer = Vec::new();
      file
        .read_to_end(&mut buffer)
        .await
        .map_err(|e| format!("Failed to read file: {}", e))?;

      Ok(buffer)
    }
    WadoStorageType::S3 => {
      let s3_config = config
        .s3_config
        .as_ref()
        .ok_or_else(|| "S3 config not configured for S3 storage".to_string())?;

      let bucket = crate::utils::s3::build_s3_bucket(s3_config);

      let object_path = format!("{}/{}/{}.dcm", study_uid, series_uid, instance_uid);

      if config.verbose.unwrap_or(false) {
        println!("Loading DICOM file from S3: {}", object_path);
      }

      let s3_started = Instant::now();
      let result = crate::utils::s3::s3_get_object(&bucket, &object_path).await;
      if config.verbose.unwrap_or(false) {
        println!(
          "WADO_METRIC stage=s3_get mode=legacy duration_us={}",
          s3_started.elapsed().as_micros()
        );
      }
      result.map_err(|e| format!("Failed to get object from S3: {}", e))
    }
  }
}

async fn load_dicom_metadata(
  study_uid: &str,
  series_uid: &str,
  instance_uid: &str,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<serde_json::Value, String> {
  // Load the DICOM file
  let buffer = load_dicom_file(study_uid, series_uid, instance_uid, config.clone()).await?;

  let decode_started = Instant::now();
  let metadata = dicom_metadata_json(&buffer)?;
  if config.verbose.unwrap_or(false) {
    println!(
      "WADO_METRIC stage=dicom_parse duration_us={}",
      decode_started.elapsed().as_micros()
    );
  }

  Ok(metadata)
}

fn dicom_metadata_json(buffer: &[u8]) -> std::result::Result<serde_json::Value, String> {
  let mut obj = dicom_object::from_reader(std::io::Cursor::new(buffer))
    .map_err(|e| format!("Failed to parse DICOM file: {}", e))?;
  // Metadata responses must not embed the native or encapsulated pixel payload.
  for tag in [
    dicom_core::Tag(0x7FE0, 0x0010),
    dicom_core::Tag(0x7FE0, 0x0008),
    dicom_core::Tag(0x7FE0, 0x0009),
  ] {
    obj.remove_element(tag);
  }
  dicom_json::to_value(&*obj).map_err(|e| format!("Failed to serialize DICOM metadata: {}", e))
}

async fn list_study_instances(
  config: &WadoRequestConfig,
  study_uid: &str,
) -> std::result::Result<Vec<WadoInstanceKey>, String> {
  if !matches!(&config.manifest, WadoManifestSnapshot::Disabled) {
    let started = Instant::now();
    let instances = config
      .manifest
      .study_instances(config.project_id.clone(), study_uid.to_string())
      .await?;
    if config.verbose.unwrap_or(false) {
      println!(
        "WADO_METRIC stage=manifest_lookup operation=study_list duration_us={} entries={}",
        started.elapsed().as_micros(),
        instances.len()
      );
    }
    return Ok(instances);
  }

  let started = Instant::now();
  let result = match config.storage_type {
    WadoStorageType::Filesystem => {
      let base_path = config
        .base_path
        .as_ref()
        .ok_or_else(|| "Base path not configured for filesystem storage".to_string())?;
      scan_study_instances(base_path, study_uid).await
    }
    WadoStorageType::S3 => {
      let s3_config = config
        .s3_config
        .as_ref()
        .ok_or_else(|| "S3 configuration not provided".to_string())?;
      scan_study_instances_s3(s3_config, study_uid).await
    }
  };
  if config.verbose.unwrap_or(false) {
    println!(
      "WADO_METRIC stage=legacy_instance_list operation=study_list duration_us={}",
      started.elapsed().as_micros()
    );
  }
  result
}

async fn list_series_instances(
  config: &WadoRequestConfig,
  study_uid: &str,
  series_uid: &str,
) -> std::result::Result<Vec<WadoInstanceKey>, String> {
  if !matches!(&config.manifest, WadoManifestSnapshot::Disabled) {
    let started = Instant::now();
    let instances = config
      .manifest
      .series_instances(
        config.project_id.clone(),
        study_uid.to_string(),
        series_uid.to_string(),
      )
      .await?;
    if config.verbose.unwrap_or(false) {
      println!(
        "WADO_METRIC stage=manifest_lookup operation=series_list duration_us={} entries={}",
        started.elapsed().as_micros(),
        instances.len()
      );
    }
    return Ok(instances);
  }

  let started = Instant::now();
  let result = match config.storage_type {
    WadoStorageType::Filesystem => {
      let base_path = config
        .base_path
        .as_ref()
        .ok_or_else(|| "Base path not configured for filesystem storage".to_string())?;
      scan_series_instances(base_path, study_uid, series_uid).await
    }
    WadoStorageType::S3 => {
      let s3_config = config
        .s3_config
        .as_ref()
        .ok_or_else(|| "S3 configuration not provided".to_string())?;
      scan_series_instances_s3(s3_config, study_uid, series_uid).await
    }
  };
  if config.verbose.unwrap_or(false) {
    println!(
      "WADO_METRIC stage=legacy_instance_list operation=series_list duration_us={}",
      started.elapsed().as_micros()
    );
  }
  result
}

// ============================================================================
// Route Handler Functions
// ============================================================================

async fn retrieve_study_handler(
  study_uid: String,
  accept: Option<String>,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!("Retrieve study: {}, Accept: {:?}", study_uid, accept);
  }

  // Determine response format from Accept header
  let media_type = parse_accept_header(accept.as_deref());

  let instances = list_study_instances(&config, &study_uid)
    .await
    .map_err(|e| warp::reject::custom(WadoError { message: e }))?;

  if instances.is_empty() {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Study not found or contains no instances"
        })),
        StatusCode::NOT_FOUND,
      )
      .into_response(),
    );
  }

  if config.verbose.unwrap_or(false) {
    println!("Found {} instances in study {}", instances.len(), study_uid);
  }

  build_multipart_response(instances, config.clone(), media_type)
    .await
    .map_err(|e| warp::reject::custom(WadoError { message: e }))
}

async fn retrieve_series_handler(
  study_uid: String,
  series_uid: String,
  accept: Option<String>,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve series: {}/{}, Accept: {:?}",
      study_uid, series_uid, accept
    );
  }

  // Determine response format from Accept header
  let media_type = parse_accept_header(accept.as_deref());

  let instances = list_series_instances(&config, &study_uid, &series_uid)
    .await
    .map_err(|e| warp::reject::custom(WadoError { message: e }))?;

  if instances.is_empty() {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Series not found or contains no instances"
        })),
        StatusCode::NOT_FOUND,
      )
      .into_response(),
    );
  }

  if config.verbose.unwrap_or(false) {
    println!(
      "Found {} instances in series {}/{}",
      instances.len(),
      study_uid,
      series_uid
    );
  }

  build_multipart_response(instances, config.clone(), media_type)
    .await
    .map_err(|e| warp::reject::custom(WadoError { message: e }))
}

async fn retrieve_instance_handler(
  study_uid: String,
  series_uid: String,
  instance_uid: String,
  accept: Option<String>,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve instance: {}/{}/{}, Accept: {:?}",
      study_uid, series_uid, instance_uid, accept
    );
  }

  // Determine response format from Accept header
  let media_type = parse_accept_header(accept.as_deref());

  match media_type {
    WadoMediaType::Dicom => {
      // Return raw DICOM file
      match load_dicom_file(&study_uid, &series_uid, &instance_uid, config).await {
        Ok(buffer) => Ok(
          warp::http::Response::builder()
            .header("Content-Type", "application/dicom")
            .status(StatusCode::OK)
            .body(Bytes::from(buffer))
            .unwrap()
            .into_response(),
        ),
        Err(e) => Ok(
          warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "error": e
            })),
            StatusCode::NOT_FOUND,
          )
          .into_response(),
        ),
      }
    }
    WadoMediaType::DicomJson => {
      // Return metadata as JSON
      match load_dicom_metadata(&study_uid, &series_uid, &instance_uid, config).await {
        Ok(json) => Ok(
          warp::http::Response::builder()
            .header("Content-Type", "application/dicom+json")
            .status(StatusCode::OK)
            .body(Bytes::from(serde_json::to_vec(&json).unwrap()))
            .unwrap()
            .into_response(),
        ),
        Err(e) => Ok(
          warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "error": e
            })),
            StatusCode::NOT_FOUND,
          )
          .into_response(),
        ),
      }
    }
    WadoMediaType::DicomXml => Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "XML format not yet implemented"
        })),
        StatusCode::NOT_IMPLEMENTED,
      )
      .into_response(),
    ),
  }
}

async fn retrieve_study_metadata_handler(
  study_uid: String,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!("Retrieve study metadata: {}", study_uid);
  }

  let instances = list_study_instances(&config, &study_uid)
    .await
    .map_err(|e| warp::reject::custom(WadoError { message: e }))?;

  if instances.is_empty() {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Study not found or contains no instances"
        })),
        StatusCode::NOT_FOUND,
      )
      .into_response(),
    );
  }

  if config.verbose.unwrap_or(false) {
    println!("Found {} instances in study {}", instances.len(), study_uid);
  }

  // Load metadata for all instances
  let mut metadata_array = Vec::new();
  for (study_uid, series_uid, instance_uid) in instances {
    match load_dicom_metadata(&study_uid, &series_uid, &instance_uid, config.clone()).await {
      Ok(metadata) => metadata_array.push(metadata),
      Err(e) => {
        if config.verbose.unwrap_or(false) {
          println!(
            "Failed to load metadata for {}/{}/{}: {}",
            study_uid, series_uid, instance_uid, e
          );
        }
      }
    }
  }

  if metadata_array.is_empty() {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Failed to load metadata for any instance in study"
        })),
        StatusCode::INTERNAL_SERVER_ERROR,
      )
      .into_response(),
    );
  }

  Ok(
    warp::http::Response::builder()
      .header("Content-Type", "application/dicom+json")
      .status(StatusCode::OK)
      .body(Bytes::from(serde_json::to_vec(&metadata_array).unwrap()))
      .unwrap()
      .into_response(),
  )
}

async fn retrieve_series_metadata_handler(
  study_uid: String,
  series_uid: String,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!("Retrieve series metadata: {}/{}", study_uid, series_uid);
  }

  let instances = list_series_instances(&config, &study_uid, &series_uid)
    .await
    .map_err(|e| warp::reject::custom(WadoError { message: e }))?;

  if instances.is_empty() {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Series not found or contains no instances"
        })),
        StatusCode::NOT_FOUND,
      )
      .into_response(),
    );
  }

  if config.verbose.unwrap_or(false) {
    println!(
      "Found {} instances in series {}/{}",
      instances.len(),
      study_uid,
      series_uid
    );
  }

  // Load metadata for all instances
  let mut metadata_array = Vec::new();
  for (study_uid, series_uid, instance_uid) in instances {
    match load_dicom_metadata(&study_uid, &series_uid, &instance_uid, config.clone()).await {
      Ok(metadata) => metadata_array.push(metadata),
      Err(e) => {
        if config.verbose.unwrap_or(false) {
          println!(
            "Failed to load metadata for {}/{}/{}: {}",
            study_uid, series_uid, instance_uid, e
          );
        }
      }
    }
  }

  if metadata_array.is_empty() {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Failed to load metadata for any instance in series"
        })),
        StatusCode::INTERNAL_SERVER_ERROR,
      )
      .into_response(),
    );
  }

  Ok(
    warp::http::Response::builder()
      .header("Content-Type", "application/dicom+json")
      .status(StatusCode::OK)
      .body(Bytes::from(serde_json::to_vec(&metadata_array).unwrap()))
      .unwrap()
      .into_response(),
  )
}

async fn retrieve_instance_metadata_handler(
  study_uid: String,
  series_uid: String,
  instance_uid: String,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve instance metadata: {}/{}/{}",
      study_uid, series_uid, instance_uid
    );
  }

  match load_dicom_metadata(&study_uid, &series_uid, &instance_uid, config).await {
    Ok(json) => {
      // DICOM JSON format requires array of objects
      Ok(
        warp::http::Response::builder()
          .header("Content-Type", "application/dicom+json")
          .status(StatusCode::OK)
          .body(Bytes::from(serde_json::to_vec(&vec![json]).unwrap()))
          .unwrap()
          .into_response(),
      )
    }
    Err(e) => Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": e
        })),
        StatusCode::NOT_FOUND,
      )
      .into_response(),
    ),
  }
}

async fn retrieve_frames_handler(
  study_uid: String,
  series_uid: String,
  instance_uid: String,
  frame_list: String,
  accept: Option<String>,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve frames: {}/{}/{}/frames/{}, Accept: {:?}",
      study_uid, series_uid, instance_uid, frame_list, accept
    );
  }

  if !accepts_uncompressed_frames(accept.as_deref()) {
    return Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
          "error": "Only uncompressed multipart frame responses are supported"
        })),
        StatusCode::NOT_ACCEPTABLE,
      )
      .into_response(),
    );
  }

  // Parse frame list
  let frame_numbers = match parse_frame_list(&frame_list) {
    Ok(frames) => frames,
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Invalid frame list: {}", e)
          })),
          StatusCode::BAD_REQUEST,
        )
        .into_response(),
      );
    }
  };

  // Load DICOM file
  let buffer = match load_dicom_file(&study_uid, &series_uid, &instance_uid, config.clone()).await {
    Ok(buf) => buf,
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Failed to load DICOM file: {}", e)
          })),
          StatusCode::NOT_FOUND,
        )
        .into_response(),
      );
    }
  };

  let extraction = tokio::task::spawn_blocking(move || extract_frames(&buffer, &frame_numbers)).await;
  let result = match extraction {
    Ok(result) => result,
    Err(error) => {
      eprintln!("WADO frame extraction task failed: {}", error);
      Err("Frame extraction task failed".to_string())
    }
  };
  match result {
    Ok(response) => Ok(response),
    Err(e) => Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": format!("Failed to extract frames: {}", e)
        })),
        StatusCode::INTERNAL_SERVER_ERROR,
      )
      .into_response(),
    ),
  }
}

async fn retrieve_bulkdata_handler(
  study_uid: String,
  series_uid: String,
  instance_uid: String,
  attribute_path: String,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve bulkdata: {}/{}/{}, attribute: {}",
      study_uid, series_uid, instance_uid, attribute_path
    );
  }

  // Parse attribute path (e.g., "7FE00010" for PixelData)
  let tag_str = attribute_path.replace("-", "");

  // Load DICOM file
  let buffer = match load_dicom_file(&study_uid, &series_uid, &instance_uid, config.clone()).await {
    Ok(buf) => buf,
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Failed to load DICOM file: {}", e)
          })),
          StatusCode::NOT_FOUND,
        )
        .into_response(),
      );
    }
  };

  // Parse DICOM file to extract attribute
  use dicom_object::from_reader;
  use std::io::Cursor;

  let obj = match from_reader(Cursor::new(&buffer)) {
    Ok(obj) => obj,
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Failed to parse DICOM file: {}", e)
          })),
          StatusCode::INTERNAL_SERVER_ERROR,
        )
        .into_response(),
      );
    }
  };

  // Parse tag from hex string (e.g., "7FE00010" -> Tag(0x7FE0, 0x0010))
  if tag_str.len() != 8 {
    return Ok(warp::reply::with_status(
            warp::reply::json(&serde_json::json!({
                "error": format!("Invalid tag format: {}. Expected 8 hex digits (e.g., 7FE00010)", tag_str)
            })),
            StatusCode::BAD_REQUEST,
        ).into_response());
  }

  let group = match u16::from_str_radix(&tag_str[0..4], 16) {
    Ok(g) => g,
    Err(_) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Invalid tag group: {}", &tag_str[0..4])
          })),
          StatusCode::BAD_REQUEST,
        )
        .into_response(),
      );
    }
  };

  let element = match u16::from_str_radix(&tag_str[4..8], 16) {
    Ok(e) => e,
    Err(_) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Invalid tag element: {}", &tag_str[4..8])
          })),
          StatusCode::BAD_REQUEST,
        )
        .into_response(),
      );
    }
  };

  use dicom_core::Tag;
  let tag = Tag(group, element);

  // Get element by tag
  let element_data = match obj.element(tag) {
    Ok(elem) => elem,
    Err(_) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Attribute {} not found in instance", tag_str)
          })),
          StatusCode::NOT_FOUND,
        )
        .into_response(),
      );
    }
  };

  // Extract raw bytes from element
  let bytes = match element_data.to_bytes() {
    Ok(b) => b.to_vec(),
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Failed to extract bytes from attribute: {}", e)
          })),
          StatusCode::INTERNAL_SERVER_ERROR,
        )
        .into_response(),
      );
    }
  };

  if config.verbose.unwrap_or(false) {
    println!("Retrieved {} bytes for attribute {}", bytes.len(), tag_str);
  }

  // Return raw bytes with appropriate content type
  Ok(
    warp::http::Response::builder()
      .header("Content-Type", "application/octet-stream")
      .status(StatusCode::OK)
      .body(Bytes::from(bytes))
      .unwrap()
      .into_response(),
  )
}

async fn retrieve_rendered_handler(
  study_uid: String,
  series_uid: String,
  instance_uid: String,
  frame: Option<String>,
  params: std::collections::HashMap<String, String>,
  accept: Option<String>,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  let bad_frame = |message: String| {
    warp::reply::with_status(
      warp::reply::json(&serde_json::json!({ "error": message })),
      StatusCode::BAD_REQUEST,
    )
    .into_response()
  };
  let frame_number = if let Some(frame) = frame {
    match frame.parse::<u32>() {
      Ok(number) if number > 0 && frame.bytes().all(|b| b.is_ascii_digit()) => Some(number - 1),
      _ => return Ok(bad_frame("Expected a single positive 1-based frame number".into())),
    }
  } else {
    None
  };
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve rendered: {}/{}/{}, params: {:?}",
      study_uid, series_uid, instance_uid, params
    );
  }

  // Load DICOM file
  let buffer = match load_dicom_file(&study_uid, &series_uid, &instance_uid, config.clone()).await {
    Ok(buf) => buf,
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Failed to load DICOM file: {}", e)
          })),
          StatusCode::NOT_FOUND,
        )
        .into_response(),
      );
    }
  };

  if let Some(frame) = frame_number {
    let obj = match dicom_object::from_reader(std::io::Cursor::new(&buffer)) {
      Ok(obj) => obj,
      Err(e) => {
        return Ok(warp::reply::with_status(
          warp::reply::json(&serde_json::json!({ "error": format!("Failed to parse DICOM: {}", e) })),
          StatusCode::INTERNAL_SERVER_ERROR,
        ).into_response());
      }
    };
    let count = obj.element(dicom_dictionary_std::tags::NUMBER_OF_FRAMES)
      .ok().and_then(|e| e.to_int::<u32>().ok()).unwrap_or(1);
    if frame >= count {
      return Ok(bad_frame(format!("Frame {} out of range (1-{})", frame + 1, count)));
    }
  }

  // Parse query parameters
  let viewport = params.get("viewport").map(|s| s.as_str());
  let quality = params
    .get("quality")
    .and_then(|s| s.parse::<u8>().ok())
    .unwrap_or(90);
  let window = params.get("window").map(|s| s.as_str());

  // Determine output format from Accept header
  let format = accept.as_deref().unwrap_or("image/jpeg").to_lowercase();

  match render_dicom_image(&buffer, viewport, Some(quality), window, &format, frame_number).await {
    Ok((image_bytes, content_type)) => Ok(
      warp::http::Response::builder()
        .header("Content-Type", content_type)
        .status(StatusCode::OK)
        .body(Bytes::from(image_bytes))
        .unwrap()
        .into_response(),
    ),
    Err(e) => Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": format!("Failed to render image: {}", e)
        })),
        StatusCode::INTERNAL_SERVER_ERROR,
      )
      .into_response(),
    ),
  }
}

async fn retrieve_thumbnail_handler(
  study_uid: String,
  series_uid: String,
  instance_uid: String,
  params: std::collections::HashMap<String, String>,
  accept: Option<String>,
  config: Arc<WadoRequestConfig>,
) -> std::result::Result<Response, warp::Rejection> {
  if config.verbose.unwrap_or(false) {
    println!(
      "Retrieve thumbnail: {}/{}/{}, params: {:?}",
      study_uid, series_uid, instance_uid, params
    );
  }

  // Load DICOM file
  let buffer = match load_dicom_file(&study_uid, &series_uid, &instance_uid, config.clone()).await {
    Ok(buf) => buf,
    Err(e) => {
      return Ok(
        warp::reply::with_status(
          warp::reply::json(&serde_json::json!({
              "error": format!("Failed to load DICOM file: {}", e)
          })),
          StatusCode::NOT_FOUND,
        )
        .into_response(),
      );
    }
  };

  // Get thumbnail options from config or params
  let viewport = if let Some(vp) = params.get("viewport") {
    vp.clone()
  } else if let Some(opts) = config.thumbnail_options.as_ref() {
    format!(
      "{},{}",
      opts.width.unwrap_or(200),
      opts.height.unwrap_or(200)
    )
  } else {
    "200,200".to_string()
  };
  let viewport_str = viewport.as_str();

  let quality = params
    .get("quality")
    .and_then(|s| s.parse::<u8>().ok())
    .or(
      config
        .thumbnail_options
        .as_ref()
        .and_then(|opts| opts.quality),
    )
    .unwrap_or(80);

  // Determine output format
  let format = accept.as_deref().unwrap_or("image/jpeg").to_lowercase();

  match render_dicom_image(&buffer, Some(viewport_str), Some(quality), None, &format, None).await {
    Ok((image_bytes, content_type)) => Ok(
      warp::http::Response::builder()
        .header("Content-Type", content_type)
        .status(StatusCode::OK)
        .body(Bytes::from(image_bytes))
        .unwrap()
        .into_response(),
    ),
    Err(e) => Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": format!("Failed to render thumbnail: {}", e)
        })),
        StatusCode::INTERNAL_SERVER_ERROR,
      )
      .into_response(),
    ),
  }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Parse frame list string into vector of frame numbers
/// Formats: "1" or "1,3,5" or "1-10" or "1,3-5,7"
fn parse_frame_list(frame_list: &str) -> std::result::Result<Vec<usize>, String> {
  let mut frames = Vec::new();

  for part in frame_list.split(',') {
    let part = part.trim();

    if part.contains('-') {
      // Range: "1-10"
      let range_parts: Vec<&str> = part.split('-').collect();
      if range_parts.len() != 2 {
        return Err(format!("Invalid range format: {}", part));
      }

      let start: usize = range_parts[0]
        .parse()
        .map_err(|_| format!("Invalid start number: {}", range_parts[0]))?;
      let end: usize = range_parts[1]
        .parse()
        .map_err(|_| format!("Invalid end number: {}", range_parts[1]))?;

      if start > end {
        return Err(format!("Invalid range: start ({}) > end ({})", start, end));
      }

      for i in start..=end {
        frames.push(i);
      }
    } else {
      // Single frame: "1"
      let frame: usize = part
        .parse()
        .map_err(|_| format!("Invalid frame number: {}", part))?;
      frames.push(frame);
    }
  }

  if frames.is_empty() {
    return Err("Empty frame list".to_string());
  }

  // Remove duplicates and sort
  frames.sort_unstable();
  frames.dedup();

  Ok(frames)
}

fn accepts_uncompressed_frames(accept: Option<&str>) -> bool {
  let Some(accept) = accept else { return true };
  accept.split(',').any(|range| {
    let mut parts = range.split(';');
    let media_type = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if !matches!(media_type.as_str(), "*/*" | "multipart/*" | "multipart/related" | "application/octet-stream") {
      return false;
    }
    let mut valid = true;
    for parameter in parts {
      let Some((key, value)) = parameter.trim().split_once('=') else {
        return false;
      };
      let key = key.trim().to_ascii_lowercase();
      let value = value.trim().trim_matches('"').to_ascii_lowercase();
      match key.as_str() {
        "type" => valid &= value == "application/octet-stream",
        "transfer-syntax" => valid &= matches!(value.as_str(), "*" | "1.2.840.10008.1.2.1"),
        "q" => valid &= value.parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0),
        _ => valid = false,
      }
    }
    valid
  })
}

/// Extract frames from DICOM pixel data
fn extract_frames(
  buffer: &[u8],
  frame_numbers: &[usize],
) -> std::result::Result<Response, String> {
  let obj = dicom_object::from_reader(std::io::Cursor::new(buffer))
    .map_err(|e| format!("Failed to parse DICOM file: {}", e))?;

  let num_frames = match obj.element(dicom_dictionary_std::tags::NUMBER_OF_FRAMES) {
    Ok(element) => element.to_int::<u32>().map_err(|e| format!("Invalid number of frames: {}", e))?,
    Err(_) => 1,
  } as usize;

  // Validate frame numbers
  for &frame_num in frame_numbers {
    if frame_num < 1 || frame_num > num_frames {
      return Err(format!(
        "Frame {} out of range (1-{})",
        frame_num, num_frames
      ));
    }
  }

  #[cfg(feature = "transcode")]
  {
    use dicom_core::value::Value;
    use dicom_pixeldata::PixelDecoder;

    if cfg!(target_endian = "big") {
      return Err("Frame extraction is not supported on big-endian hosts".to_string());
    }

    // Get pixel data info
    let rows = obj
      .element(dicom_dictionary_std::tags::ROWS)
      .map_err(|e| format!("Failed to read rows: {}", e))?
      .to_int::<u16>()
      .map_err(|e| format!("Failed to convert rows: {}", e))? as usize;

    let columns = obj
      .element(dicom_dictionary_std::tags::COLUMNS)
      .map_err(|e| format!("Failed to read columns: {}", e))?
      .to_int::<u16>()
      .map_err(|e| format!("Failed to convert columns: {}", e))? as usize;

    let bits_allocated = obj
      .element(dicom_dictionary_std::tags::BITS_ALLOCATED)
      .map_err(|e| format!("Failed to read bits allocated: {}", e))?
      .to_int::<u16>()
      .map_err(|e| format!("Failed to convert bits allocated: {}", e))?
      as usize;

    let samples_per_pixel = obj
      .element(dicom_dictionary_std::tags::SAMPLES_PER_PIXEL)
      .map_err(|e| format!("Failed to read samples per pixel: {}", e))?
      .to_int::<u16>()
      .map_err(|e| format!("Failed to convert samples per pixel: {}", e))?
      as usize;

    if rows == 0 || columns == 0 || samples_per_pixel == 0 || !matches!(bits_allocated, 8 | 16 | 32) {
      return Err("Unsupported pixel dimensions or bits allocated".to_string());
    }
    let frame_size = rows.checked_mul(columns)
      .and_then(|size| size.checked_mul(samples_per_pixel))
      .and_then(|size| size.checked_mul(bits_allocated / 8))
      .ok_or("Frame size overflow")?;
    let pixel_data = obj
      .element(dicom_dictionary_std::tags::PIXEL_DATA)
      .map_err(|e| format!("Failed to get pixel data element: {}", e))?;
    let is_compressed = matches!(pixel_data.value(), Value::PixelSequence(_));
    if is_compressed {
      let photometric = obj.element(dicom_dictionary_std::tags::PHOTOMETRIC_INTERPRETATION)
        .map_err(|e| format!("Failed to read photometric interpretation: {}", e))?
        .to_str().map_err(|e| format!("Invalid photometric interpretation: {}", e))?;
      if samples_per_pixel != 1 || !matches!(photometric.trim(), "MONOCHROME1" | "MONOCHROME2") || !matches!(bits_allocated, 8 | 16) {
        return Err("Compressed color or non-8/16-bit frames cannot be returned without changing their metadata".to_string());
      }
    }
    let uncompressed = if is_compressed {
      None
    } else {
      Some(pixel_data.to_bytes().map_err(|e| format!("Failed to get raw pixel data: {}", e))?)
    };

    // Build multipart response
    let boundary = format!("boundary_{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::new();

    for &frame_num in frame_numbers {
      let frame_index = frame_num - 1;
      let frame_data = if let Some(bytes) = &uncompressed {
        let offset = frame_index.checked_mul(frame_size).ok_or("Frame offset overflow")?;
        let end = offset.checked_add(frame_size).ok_or("Frame offset overflow")?;
        bytes.get(offset..end).ok_or_else(|| format!("Frame {} exceeds pixel data size", frame_num))?.to_vec()
      } else {
        let frame = u32::try_from(frame_index).map_err(|_| "Frame index overflow")?;
        let decoded = obj.decode_pixel_data_frame(frame)
          .map_err(|e| format!("Failed to decode frame {}: {}", frame_num, e))?;
        if decoded.data().len() != frame_size {
          return Err(format!("Decoded frame {} has an unexpected size", frame_num));
        }
        decoded.data().to_vec()
      };
      // Add boundary
      body.extend_from_slice(format!("\r\n--{}\r\n", boundary).as_bytes());
      body.extend_from_slice(b"Content-Type: application/octet-stream; transfer-syntax=1.2.840.10008.1.2.1\r\n\r\n");

      // Extract frame data
      body.extend_from_slice(&frame_data);
    }

    // Final boundary
    body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

    Ok(
      warp::http::Response::builder()
        .status(StatusCode::OK)
        .header(
          "Content-Type",
          format!(
            "multipart/related; type=\"application/octet-stream\"; transfer-syntax=1.2.840.10008.1.2.1; boundary=\"{}\"",
            boundary
          ),
        )
        .body(body.into())
        .unwrap(),
    )
  }

  #[cfg(not(feature = "transcode"))]
  {
    Err("Frame extraction requires the 'transcode' feature to be enabled".to_string())
  }
}

/// Scans filesystem storage for all instances in a study
async fn scan_study_instances(
  base_path: &str,
  study_uid: &str,
) -> std::result::Result<Vec<(String, String, String)>, String> {
  let mut instances = Vec::new();
  let study_path = format!("{}/{}", base_path, study_uid);

  let mut entries = tokio::fs::read_dir(&study_path)
    .await
    .map_err(|e| format!("Failed to read study directory: {}", e))?;

  while let Some(series_entry) = entries
    .next_entry()
    .await
    .map_err(|e| format!("Failed to read series entry: {}", e))?
  {
    if !series_entry
      .file_type()
      .await
      .map_err(|e| format!("Failed to get file type: {}", e))?
      .is_dir()
    {
      continue;
    }

    let series_uid = series_entry.file_name().to_string_lossy().to_string();
    let series_path = series_entry.path();

    let mut series_entries = tokio::fs::read_dir(&series_path)
      .await
      .map_err(|e| format!("Failed to read series directory: {}", e))?;

    while let Some(instance_entry) = series_entries
      .next_entry()
      .await
      .map_err(|e| format!("Failed to read instance entry: {}", e))?
    {
      let file_name = instance_entry.file_name().to_string_lossy().to_string();
      if file_name.ends_with(".dcm") {
        let instance_uid = file_name.trim_end_matches(".dcm").to_string();
        instances.push((study_uid.to_string(), series_uid.clone(), instance_uid));
      }
    }
  }

  Ok(instances)
}

/// Scans filesystem storage for all instances in a series
async fn scan_series_instances(
  base_path: &str,
  study_uid: &str,
  series_uid: &str,
) -> std::result::Result<Vec<(String, String, String)>, String> {
  let mut instances = Vec::new();
  let series_path = format!("{}/{}/{}", base_path, study_uid, series_uid);

  let mut entries = tokio::fs::read_dir(&series_path)
    .await
    .map_err(|e| format!("Failed to read series directory: {}", e))?;

  while let Some(instance_entry) = entries
    .next_entry()
    .await
    .map_err(|e| format!("Failed to read instance entry: {}", e))?
  {
    let file_name = instance_entry.file_name().to_string_lossy().to_string();
    if file_name.ends_with(".dcm") {
      let instance_uid = file_name.trim_end_matches(".dcm").to_string();
      instances.push((study_uid.to_string(), series_uid.to_string(), instance_uid));
    }
  }

  Ok(instances)
}

/// Scans S3 storage for all instances in a study
async fn scan_study_instances_s3(
  s3_config: &crate::utils::S3Config,
  study_uid: &str,
) -> std::result::Result<Vec<(String, String, String)>, String> {
  let bucket = crate::utils::s3::build_s3_bucket(s3_config);
  let prefix = format!("{}/", study_uid);

  // List all objects with the study prefix
  let objects = crate::utils::s3::s3_list_objects(&bucket, &prefix)
    .await
    .map_err(|e| format!("Failed to list S3 objects: {}", e))?;

  let mut instances = Vec::new();

  for object_key in objects {
    // Expected format: {studyUID}/{seriesUID}/{instanceUID}.dcm
    if !object_key.ends_with(".dcm") {
      continue;
    }

    let parts: Vec<&str> = object_key.split('/').collect();
    if parts.len() >= 3 {
      let study = parts[0].to_string();
      let series = parts[1].to_string();
      let instance = parts[2].trim_end_matches(".dcm").to_string();
      instances.push((study, series, instance));
    }
  }

  Ok(instances)
}

/// Scans S3 storage for all instances in a series
async fn scan_series_instances_s3(
  s3_config: &crate::utils::S3Config,
  study_uid: &str,
  series_uid: &str,
) -> std::result::Result<Vec<(String, String, String)>, String> {
  let bucket = crate::utils::s3::build_s3_bucket(s3_config);
  let prefix = format!("{}/{}/", study_uid, series_uid);

  // List all objects with the series prefix
  let objects = crate::utils::s3::s3_list_objects(&bucket, &prefix)
    .await
    .map_err(|e| format!("Failed to list S3 objects: {}", e))?;

  let mut instances = Vec::new();

  for object_key in objects {
    // Expected format: {studyUID}/{seriesUID}/{instanceUID}.dcm
    if !object_key.ends_with(".dcm") {
      continue;
    }

    let parts: Vec<&str> = object_key.split('/').collect();
    if parts.len() >= 3 {
      let instance = parts[2].trim_end_matches(".dcm").to_string();
      instances.push((study_uid.to_string(), series_uid.to_string(), instance));
    }
  }

  Ok(instances)
}

/// Builds a multipart/related response with multiple DICOM instances
async fn build_multipart_response(
  instances: Vec<(String, String, String)>,
  config: Arc<WadoRequestConfig>,
  media_type: WadoMediaType,
) -> std::result::Result<Response, String> {
  let boundary = format!("boundary_{}", uuid::Uuid::new_v4().simple());
  let mut body = Vec::new();

  for (study_uid, series_uid, instance_uid) in instances {
    // Add boundary
    body.extend_from_slice(format!("\r\n--{}\r\n", boundary).as_bytes());

    match media_type {
      WadoMediaType::Dicom => {
        // Load DICOM file
        let dicom_data =
          load_dicom_file(&study_uid, &series_uid, &instance_uid, config.clone()).await?;

        body.extend_from_slice(b"Content-Type: application/dicom\r\n\r\n");
        body.extend_from_slice(&dicom_data);
      }
      WadoMediaType::DicomJson => {
        // Load DICOM metadata as JSON
        let metadata =
          load_dicom_metadata(&study_uid, &series_uid, &instance_uid, config.clone()).await?;

        body.extend_from_slice(b"Content-Type: application/dicom+json\r\n\r\n");
        let metadata_str = serde_json::to_string(&metadata)
          .map_err(|e| format!("Failed to serialize metadata: {}", e))?;
        body.extend_from_slice(metadata_str.as_bytes());
      }
      WadoMediaType::DicomXml => {
        return Err("DICOM XML format not yet supported".to_string());
      }
    }
  }

  // Final boundary
  body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

  let content_type = match media_type {
    WadoMediaType::Dicom => {
      format!(
        "multipart/related; type=\"application/dicom\"; boundary=\"{}\"",
        boundary
      )
    }
    WadoMediaType::DicomJson => {
      format!(
        "multipart/related; type=\"application/dicom+json\"; boundary=\"{}\"",
        boundary
      )
    }
    WadoMediaType::DicomXml => {
      format!(
        "multipart/related; type=\"application/dicom+xml\"; boundary=\"{}\"",
        boundary
      )
    }
  };

  Ok(
    warp::http::Response::builder()
      .status(StatusCode::OK)
      .header("Content-Type", content_type)
      .body(body.into())
      .unwrap(),
  )
}

fn parse_accept_header(accept: Option<&str>) -> WadoMediaType {
  match accept {
    Some(header) => {
      let lower = header.to_lowercase();
      if lower.contains("application/dicom+json") {
        WadoMediaType::DicomJson
      } else if lower.contains("application/dicom+xml") {
        WadoMediaType::DicomXml
      } else {
        WadoMediaType::Dicom
      }
    }
    None => WadoMediaType::Dicom,
  }
}

async fn handle_rejection(err: warp::Rejection) -> std::result::Result<Response, warp::Rejection> {
  if let Some(auth_failure) = err.find::<WadoAuthFailure>() {
    let mut response = warp::reply::json(&serde_json::json!({
      "error": auth_failure.message,
    }))
    .into_response();
    *response.status_mut() = auth_failure.status;
    if auth_failure.status == StatusCode::UNAUTHORIZED {
      response.headers_mut().insert(
        warp::http::header::WWW_AUTHENTICATE,
        warp::http::HeaderValue::from_static("Bearer"),
      );
    }
    Ok(response)
  } else if err.is_not_found() {
    Ok(
      warp::reply::with_status(
        warp::reply::json(&serde_json::json!({
            "error": "Not found"
        })),
        StatusCode::NOT_FOUND,
      )
      .into_response(),
    )
  } else {
    Err(err)
  }
}

/// Render DICOM image to standard image format (JPEG/PNG)
async fn render_dicom_image(
  buffer: &[u8],
  viewport: Option<&str>,
  quality: Option<u8>,
  window: Option<&str>,
  format: &str,
  frame_number: Option<u32>,
) -> std::result::Result<(Vec<u8>, &'static str), String> {
  use crate::utils::image_processing::{
    parse_viewport, parse_window, render_dicom_image as render_image, ImageOutputFormat,
    ImageRenderOptions,
  };

  // Parse viewport if provided
  let (width, height) = if let Some(vp) = viewport {
    let (w, h) = parse_viewport(vp)?;
    (Some(w), Some(h))
  } else {
    (None, None)
  };

  // Parse window if provided
  let (window_center, window_width) = if let Some(w) = window {
    let (c, w) = parse_window(w)?;
    (Some(c), Some(w))
  } else {
    (None, None)
  };

  // Create render options with VOI LUT support for WADO-RS
  // Apply VOI LUT if window parameters are not manually specified
  let options = ImageRenderOptions {
    width,
    height,
    quality,
    window_center,
    window_width,
    apply_voi_lut: Some(window_center.is_none() && window_width.is_none()),
    rescale_intercept: None, // Let utility read from file
    rescale_slope: None,     // Let utility read from file
    convert_to_8bit: None,   // Always 8-bit for rendered output
    frame_number,
    format: ImageOutputFormat::from_mime_type(format),
  };

  // Render the image
  let output = render_image(buffer, &options)?;
  let content_type = options.format.content_type();

  Ok((output, content_type))
}

// ============================================================================
// WADO-RS CORS Configuration Guide
// ============================================================================

/*
 * WADO-RS CORS (Cross-Origin Resource Sharing) Configuration
 *
 * This module provides CORS support for WADO-RS servers to enable web-based
 * DICOM applications to retrieve medical imaging data from different origins.
 *
 * ## DICOM Standard Reference
 * - **DICOM PS3.18 Section 8:** WADO-RS (Web Access to DICOM Objects)
 * - **W3C CORS Specification:** https://www.w3.org/TR/cors/
 *
 * ## What is CORS?
 *
 * Cross-Origin Resource Sharing (CORS) is a security mechanism that allows
 * web applications running at one origin (domain) to access resources from
 * a different origin. Browsers enforce the Same-Origin Policy (SOP) by default,
 * which blocks cross-origin requests unless the server explicitly allows them
 * via CORS headers.
 *
 * ## When to Enable CORS
 *
 * Enable CORS when your WADO-RS server needs to be accessed by:
 *
 * 1. **Web-based DICOM Viewers:**
 *    - OHIF Viewer (https://ohif.org)
 *    - Cornerstone-based applications
 *    - Radiant DICOM Viewer web interface
 *    - Custom React/Vue/Angular medical imaging apps
 *
 * 2. **Single-Page Applications (SPAs):**
 *    - Frontend served from different domain than PACS/WADO server
 *    - Development environments (frontend: localhost:3000, backend: localhost:8042)
 *    - Microservices architecture with separate services
 *
 * 3. **Mobile Applications:**
 *    - Hybrid apps using WebView (React Native, Ionic, Cordova)
 *    - Progressive Web Apps (PWAs) accessing DICOM services
 *
 * 4. **Integration Scenarios:**
 *    - Hospital portals embedding DICOM viewers
 *    - Telemedicine platforms accessing imaging studies
 *    - Research platforms with web-based analysis tools
 *
 * ## CORS Configuration Options
 *
 * The `WadoServerConfig` object supports the following CORS options:
 *
 * ### 1. `enableCors` (boolean, default: false)
 *
 * Master switch to enable/disable CORS support.
 *
 * ```typescript
 * // CORS disabled (default) - restrictive, internal network only
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: false
 * });
 *
 * // CORS enabled - allows cross-origin requests
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: true
 * });
 * ```
 *
 * ### 2. `corsAllowedOrigins` (string, optional)
 *
 * Comma-separated list of allowed origins. If not specified, allows all origins (*).
 *
 * **Recommended for Production:** Always specify exact origins in production.
 *
 * ```typescript
 * // Allow single origin
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: true,
 *   corsAllowedOrigins: 'https://viewer.hospital.com'
 * });
 *
 * // Allow multiple origins (comma-separated)
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: true,
 *   corsAllowedOrigins: 'https://viewer.hospital.com,https://app.hospital.com,https://research.hospital.com'
 * });
 *
 * // Allow all origins (development only!)
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: true,
 *   corsAllowedOrigins: undefined  // or omit this property
 * });
 * ```
 *
 * ### 3. `verbose` (boolean, default: false)
 *
 * Enable verbose logging to see CORS configuration at startup.
 *
 * ```typescript
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: true,
 *   corsAllowedOrigins: 'https://viewer.hospital.com',
 *   verbose: true  // Log CORS configuration
 * });
 * ```
 *
 * ## CORS Headers Sent by WADO-RS
 *
 * When CORS is enabled, the server automatically adds these headers:
 *
 * - **Access-Control-Allow-Origin:** Allowed origin(s)
 * - **Access-Control-Allow-Methods:** GET, OPTIONS
 * - **Access-Control-Allow-Headers:** Content-Type, Accept, Authorization
 *
 * ## Security Best Practices
 *
 * ### 1. Production Deployments
 *
 * **DO:**
 * - Always specify exact allowed origins
 * - Use HTTPS for all production endpoints
 * - Implement authentication/authorization with CORS
 * - Regularly review and update allowed origins
 * - Monitor CORS errors in logs
 *
 * **DON'T:**
 * - Use wildcard (*) in production
 * - Allow HTTP origins in production (HTTPS only)
 * - Disable CORS without firewall protection
 * - Share credentials across untrusted origins
 *
 * ```typescript
 * // ✅ GOOD: Production configuration
 * const wado = new WadoServer(443, {
 *   storageType: 'S3',
 *   s3Config: { /* S3 settings */ },
 *   enableCors: true,
 *   corsAllowedOrigins: 'https://viewer.hospital.com',
 *   verbose: false
 * });
 *
 * // ❌ BAD: Insecure production configuration
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: true,
 *   // No corsAllowedOrigins specified = allows all origins!
 *   verbose: false
 * });
 * ```
 *
 * ### 2. Development Environments
 *
 * For local development, you can use more permissive CORS settings:
 *
 * ```typescript
 * // Development: Allow localhost origins
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: './testdata',
 *   enableCors: true,
 *   corsAllowedOrigins: 'http://localhost:3000,http://localhost:5173',
 *   verbose: true
 * });
 * ```
 *
 * ### 3. Network Segmentation
 *
 * If your WADO server is only accessible within a hospital network,
 * you may choose to disable CORS and rely on network-level security:
 *
 * ```typescript
 * // Internal network only - no CORS needed
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: '/path/to/dicom',
 *   enableCors: false  // Network firewall provides security
 * });
 * ```
 *
 * ## Complete Usage Examples
 *
 * ### Example 1: OHIF Viewer Integration
 *
 * ```typescript
 * import { WadoServer } from '@nuxthealth/node-dicom';
 *
 * // WADO server for OHIF Viewer
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: './dicom-storage',
 *   enableCors: true,
 *   corsAllowedOrigins: 'http://localhost:3000',  // OHIF development server
 *   enableMetadata: true,
 *   enableFrames: true,
 *   enableRendered: true,
 *   enableThumbnail: true,
 *   verbose: true
 * });
 *
 * wado.start();
 * console.log('WADO-RS server ready for OHIF Viewer');
 * ```
 *
 * ### Example 2: Multi-Origin Production Setup
 *
 * ```typescript
 * // Production: Multiple hospital viewer origins
 * const wado = new WadoServer(443, {
 *   storageType: 'S3',
 *   s3Config: {
 *     endpoint: 'https://s3.amazonaws.com',
 *     region: 'us-east-1',
 *     bucket: 'hospital-dicom-prod',
 *     accessKeyId: process.env.AWS_ACCESS_KEY_ID,
 *     secretAccessKey: process.env.AWS_SECRET_ACCESS_KEY
 *   },
 *   enableCors: true,
 *   corsAllowedOrigins: [
 *     'https://radiology.hospital.com',
 *     'https://cardiology.hospital.com',
 *     'https://oncology.hospital.com'
 *   ].join(','),
 *   enableMetadata: true,
 *   enableFrames: true,
 *   enableRendered: true,
 *   enableThumbnail: true,
 *   verbose: false
 * });
 *
 * wado.start();
 * ```
 *
 * ### Example 3: Development with Hot Reload
 *
 * ```typescript
 * // Development with Vite/React hot reload
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: './testdata',
 *   enableCors: true,
 *   corsAllowedOrigins: 'http://localhost:5173,http://127.0.0.1:5173',
 *   enableMetadata: true,
 *   enableFrames: true,
 *   enableRendered: true,
 *   enableThumbnail: true,
 *   thumbnailOptions: {
 *     quality: 80,
 *     width: 200,
 *     height: 200
 *   },
 *   verbose: true
 * });
 *
 * wado.start();
 * console.log('🔥 WADO-RS server ready for hot reload development');
 * ```
 *
 * ## Testing CORS Configuration
 *
 * ### Using curl
 *
 * ```bash
 * # Test preflight OPTIONS request
 * curl -X OPTIONS \
 *      -H "Origin: http://localhost:3000" \
 *      -H "Access-Control-Request-Method: GET" \
 *      -H "Access-Control-Request-Headers: Content-Type" \
 *      -v http://localhost:8042/studies/1.2.3.4/instances
 *
 * # Test actual GET request with CORS
 * curl -H "Origin: http://localhost:3000" \
 *      -H "Accept: application/dicom" \
 *      -v http://localhost:8042/studies/1.2.3.4/series/5.6.7.8/instances/9.10.11.12
 *
 * # Check for Access-Control-Allow-Origin header in response
 * ```
 *
 * ### Using Browser DevTools
 *
 * Open browser console and test:
 *
 * ```javascript
 * // Retrieve DICOM instance
 * fetch('http://localhost:8042/studies/1.2.3.4/series/5.6.7.8/instances/9.10.11.12', {
 *   headers: { 'Accept': 'application/dicom' }
 * })
 *   .then(res => res.arrayBuffer())
 *   .then(data => console.log('DICOM Instance:', data))
 *   .catch(err => console.error('CORS Error:', err));
 *
 * // Retrieve metadata
 * fetch('http://localhost:8042/studies/1.2.3.4/metadata')
 *   .then(res => res.json())
 *   .then(data => console.log('Study Metadata:', data))
 *   .catch(err => console.error('CORS Error:', err));
 * ```
 *
 * ## Troubleshooting CORS Issues
 *
 * ### Error: "No 'Access-Control-Allow-Origin' header"
 *
 * **Cause:** CORS not enabled on server
 *
 * **Solution:**
 * ```typescript
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: './dicom-storage',
 *   enableCors: true  // Enable CORS
 * });
 * ```
 *
 * ### Error: "CORS policy: The 'Access-Control-Allow-Origin' header has a value that is not equal to the supplied origin"
 *
 * **Cause:** Your origin is not in the allowed origins list
 *
 * **Solution:**
 * ```typescript
 * const wado = new WadoServer(8042, {
 *   storageType: 'Filesystem',
 *   basePath: './dicom-storage',
 *   enableCors: true,
 *   corsAllowedOrigins: 'http://your-actual-origin.com'  // Add your origin
 * });
 * ```
 *
 * ### Error: Requests work in Postman/curl but fail in browser
 *
 * **Cause:** Browsers enforce CORS, command-line tools don't
 *
 * **Solution:** Configure CORS properly for browser access
 *
 * ### Error: Large images fail to load
 *
 * **Cause:** CORS headers missing on multipart responses
 *
 * **Solution:** CORS is automatically applied to all routes including multipart responses
 *
 * ## WADO-RS Specific Considerations
 *
 * ### Multipart Responses
 *
 * WADO-RS uses multipart/related responses for retrieving multiple instances.
 * CORS headers are automatically included in these responses.
 *
 * ### Binary Data Transfer
 *
 * Large DICOM files and pixel data require proper CORS configuration to work
 * in browsers. The `Access-Control-Allow-Headers` includes all necessary
 * headers for binary data transfer.
 *
 * ### Rendered/Thumbnail Endpoints
 *
 * Image rendering endpoints (JPEG/PNG) also respect CORS configuration,
 * allowing web viewers to display thumbnails and rendered images from
 * different origins.
 *
 * ## Related Documentation
 *
 * - DICOM PS3.18 WADO-RS: https://dicom.nema.org/medical/dicom/current/output/html/part18.html#sect_8
 * - MDN CORS Guide: https://developer.mozilla.org/en-US/docs/Web/HTTP/CORS
 * - OHIF Configuration: https://docs.ohif.org/
 * - Cornerstone WADO Image Loader: https://github.com/cornerstonejs/cornerstoneWADOImageLoader
 *
 * ## TypeScript Type Definitions
 *
 * ```typescript
 * interface WadoServerConfig {
 *   // Storage backend configuration
 *   storageType: 'Filesystem' | 'S3';
 *   basePath?: string;  // Required for Filesystem
 *   s3Config?: S3Config;  // Required for S3
 *
 *   // CORS configuration
 *   enableCors?: boolean;  // Enable CORS headers (default: false)
 *   corsAllowedOrigins?: string;  // Comma-separated list of allowed origins
 *
 *   // Feature flags
 *   enableMetadata?: boolean;
 *   enableFrames?: boolean;
 *   enableRendered?: boolean;
 *   enableThumbnail?: boolean;
 *   enableBulkdata?: boolean;
 *
 *   // Transcoding and rendering
 *   defaultTranscoding?: 'None' | 'JpegBaseline' | 'Jpeg2000' | 'Png' | 'Uncompressed';
 *   thumbnailOptions?: WadoRenderingOptions;
 *
 *   // Server options
 *   maxConnections?: number;
 *   enableCompression?: boolean;
 *   verbose?: boolean;  // Enable verbose logging
 * }
 *
 * class WadoServer {
 *   constructor(port: number, config: WadoServerConfig);
 *   start(): void;
 *   stop(): void;
 * }
 * ```
 *
 * ## Performance Considerations
 *
 * ### Preflight Caching
 *
 * Browsers cache preflight (OPTIONS) requests. For production:
 * - Preflight responses are cached for a short time
 * - Reduce unnecessary preflight requests by using simple requests when possible
 * - Consider Access-Control-Max-Age header for longer cache times
 *
 * ### Large File Transfers
 *
 * WADO-RS often serves large DICOM files (10MB+):
 * - Enable compression (`enableCompression: true`) for better performance
 * - Use HTTP/2 for parallel transfers
 * - Consider CDN for frequently accessed studies
 * - Monitor network bandwidth and adjust `maxConnections`
 *
 * ## Security Checklist
 *
 * Before deploying WADO-RS with CORS to production:
 *
 * - [ ] CORS enabled only when needed
 * - [ ] Specific origins listed (no wildcards)
 * - [ ] HTTPS enforced for all origins
 * - [ ] Authentication/authorization implemented
 * - [ ] Rate limiting configured
 * - [ ] Logging and monitoring in place
 * - [ ] Regular security audits scheduled
 * - [ ] Network firewall rules configured
 * - [ ] PHI access logged for HIPAA compliance
 *
 */

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn wado_metadata_preserves_tags_multiplicity_numbers_names_and_sequences() {
    use dicom_core::{dicom_value, value::DataSetSequence, DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::{FileMetaTableBuilder, InMemDicomObject};

    let position = InMemDicomObject::from_element_iter([DataElement::new(
      Tag(0x0020, 0x0032),
      VR::DS,
      dicom_value!(Strs, ["0", "0", "12.5"]),
    )]);
    let obj = InMemDicomObject::from_element_iter([
      DataElement::new(Tag(0x0008, 0x0016), VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.2")),
      DataElement::new(Tag(0x0008, 0x0018), VR::UI, PrimitiveValue::from("1.2.3.4.5")),
      DataElement::new(Tag(0x0010, 0x0010), VR::PN, PrimitiveValue::from("Example^Patient")),
      DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")),
      DataElement::new(Tag(0x0020, 0x000E), VR::UI, PrimitiveValue::from("1.2.3.4")),
      DataElement::new(Tag(0x0020, 0x0037), VR::DS, dicom_value!(Strs, ["1", "0", "0", "0", "1", "0"])),
      DataElement::new(Tag(0x0028, 0x0010), VR::US, PrimitiveValue::from(2_u16)),
      DataElement::new(Tag(0x0028, 0x0011), VR::US, PrimitiveValue::from(3_u16)),
      DataElement::new(Tag(0x0028, 0x0030), VR::DS, dicom_value!(Strs, ["0.5", "0.75"])),
      DataElement::new(Tag(0x5200, 0x9230), VR::SQ, DataSetSequence::from(vec![position])),
      DataElement::new(Tag(0x7FE0, 0x0010), VR::OW, dicom_value!(U16, [1, 2, 3, 4, 5, 6])),
    ]);
    let file = obj.with_meta(FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1")).unwrap();
    let mut buffer = Vec::new();
    file.write_all(&mut buffer).unwrap();
    let metadata = dicom_metadata_json(&buffer).unwrap();

    assert_eq!(metadata["00080018"]["Value"], serde_json::json!(["1.2.3.4.5"]));
    assert_eq!(metadata["0020000D"]["Value"], serde_json::json!(["1.2.3"]));
    assert_eq!(metadata["0020000E"]["Value"], serde_json::json!(["1.2.3.4"]));
    assert_eq!(metadata["00280010"]["Value"], serde_json::json!([2]));
    assert_eq!(metadata["00280011"]["Value"], serde_json::json!([3]));
    assert_eq!(metadata["00200037"]["Value"].as_array().unwrap().len(), 6);
    assert_eq!(metadata["00280030"]["Value"].as_array().unwrap().len(), 2);
    assert_eq!(metadata["00100010"]["Value"][0]["Alphabetic"], "Example^Patient");
    assert_eq!(metadata["52009230"]["Value"][0]["00200032"]["Value"].as_array().unwrap().len(), 3);
    assert!(metadata.get("7FE00010").is_none());
    assert!(metadata.get("00000008").is_none());
  }

  #[test]
  fn wado_metadata_rejects_invalid_dicom_bytes() {
    assert!(dicom_metadata_json(b"not a DICOM file").is_err());
  }

  fn manifest_entry(object_key: &str) -> WadoManifestEntry {
    WadoManifestEntry {
      project_id: None,
      study_instance_uid: "1.2.3".to_string(),
      series_instance_uid: "1.2.3.4".to_string(),
      sop_instance_uid: "1.2.3.4.5".to_string(),
      object: WadoObjectReference {
        storage_id: "project-store".to_string(),
        object_key: object_key.to_string(),
        version_id: Some("revision-version".to_string()),
      },
    }
  }

  fn test_server_config() -> WadoServerConfig {
    WadoServerConfig {
      storage_type: WadoStorageType::S3,
      base_path: None,
      s3_config: None,
      s3_storages: Some(vec![]),
      manifest: Some(WadoManifestConfig {
        adapter: WadoManifestAdapter::Memory,
        sqlite_path: None,
        postgres_url: None,
      }),
      auth: None,
      bind_address: Some("127.0.0.1".to_string()),
      enable_metadata: None,
      enable_frames: None,
      enable_rendered: None,
      enable_thumbnail: None,
      enable_bulkdata: None,
      default_transcoding: None,
      max_connections: None,
      enable_cors: None,
      cors_allowed_origins: None,
      enable_compression: None,
      thumbnail_options: None,
      verbose: None,
    }
  }

  #[test]
  fn manifests_are_isolated_per_server_scope_and_support_same_uids() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let older_revision =
      WadoManifestIndex::build(vec![manifest_entry("opaque/revision-a")], &storage_ids).unwrap();
    let newer_revision =
      WadoManifestIndex::build(vec![manifest_entry("opaque/revision-b")], &storage_ids).unwrap();
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );
    let legacy_key = (String::new(), uid.clone());

    assert_eq!(
      older_revision.instances[&legacy_key].object_key,
      "opaque/revision-a"
    );
    assert_eq!(
      newer_revision.instances[&legacy_key].object_key,
      "opaque/revision-b"
    );
    assert_eq!(older_revision.study_instances("1.2.3"), vec![uid.clone()]);
    assert_eq!(
      newer_revision.series_instances("1.2.3", "1.2.3.4"),
      vec![uid]
    );
  }

  #[test]
  fn manifest_scopes_identical_uids_to_different_projects() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let mut project_a = manifest_entry("opaque/project-a-instance");
    project_a.project_id = Some("project-a".to_string());
    let mut project_b = manifest_entry("opaque/project-b-instance");
    project_b.project_id = Some("project-b".to_string());
    let index = WadoManifestIndex::build(vec![project_a, project_b], &storage_ids).unwrap();
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );

    assert_eq!(
      index
        .get_for_project("project-a", &uid)
        .unwrap()
        .object_key,
      "opaque/project-a-instance"
    );
    assert_eq!(
      index
        .get_for_project("project-b", &uid)
        .unwrap()
        .object_key,
      "opaque/project-b-instance"
    );
    assert!(index.get_for_project("project-c", &uid).is_none());
  }

  #[test]
  fn manifest_replace_all_only_replaces_the_selected_project() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let mut project_a = manifest_entry("opaque/project-a-old");
    project_a.project_id = Some("project-a".to_string());
    let mut project_b = manifest_entry("opaque/project-b-old");
    project_b.project_id = Some("project-b".to_string());
    let mut index = WadoManifestIndex::build(vec![project_a], &storage_ids).unwrap();
    index
      .ingest(vec![project_b], &storage_ids, false)
      .unwrap();

    let mut project_a_replacement = manifest_entry("opaque/project-a-new");
    project_a_replacement.project_id = Some("project-a".to_string());
    index
      .ingest_for_project(
        vec![project_a_replacement],
        &storage_ids,
        true,
        Some("project-a"),
      )
      .unwrap();
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );

    assert_eq!(index.get_for_project("project-a", &uid).unwrap().object_key, "opaque/project-a-new");
    assert_eq!(index.get_for_project("project-b", &uid).unwrap().object_key, "opaque/project-b-old");
  }

  #[test]
  fn auth_claim_policy_binds_token_type_project_and_optional_scope() {
    let verifier = WadoJwtVerifier::new(WadoAuthConfig {
      jwks_url: "https://identity.example.test/keys".to_string(),
      issuer: "https://identity.example.test".to_string(),
      audience: "wado-api".to_string(),
      project_claim: Some("projects".to_string()),
      token_type_claim: "token_use".to_string(),
      token_type_value: "access".to_string(),
      scope_claim: Some("scope".to_string()),
      required_scope: Some("dicom.read".to_string()),
      allowed_algorithms: None,
      jwks_cache_seconds: None,
      jwks_timeout_seconds: None,
      clock_skew_seconds: None,
    })
    .unwrap();
    let claims = serde_json::json!({
      "token_use": "access",
      "projects": ["project-a", "project-b"],
      "scope": "openid dicom.read"
    });

    assert!(verifier.authorize_claims(&claims, "project-a").is_ok());
    assert_eq!(
      verifier.authorize_claims(&claims, "project-c").unwrap_err().status,
      StatusCode::FORBIDDEN
    );
    assert_eq!(
      verifier
        .authorize_claims(&serde_json::json!({
          "token_use": "id",
          "projects": ["project-a"],
          "scope": "dicom.read"
        }), "project-a")
        .unwrap_err()
        .status,
      StatusCode::UNAUTHORIZED
    );
    assert_eq!(
      verifier
        .authorize_claims(&serde_json::json!({
          "token_use": "access",
          "projects": ["project-a"],
          "scope": "openid"
        }), "project-a")
        .unwrap_err()
        .status,
      StatusCode::FORBIDDEN
    );
  }

  #[test]
  fn tenant_manifest_requires_project_and_pinned_version() {
    let mut entry = manifest_entry("opaque/key");
    entry.project_id = Some("project-a".to_string());
    assert!(validate_tenant_manifest_entries(std::slice::from_ref(&entry)).is_ok());

    entry.object.version_id = None;
    assert!(validate_tenant_manifest_entries(std::slice::from_ref(&entry)).is_err());
    entry.object.version_id = Some("version-1".to_string());
    entry.project_id = None;
    assert!(validate_tenant_manifest_entries(std::slice::from_ref(&entry)).is_err());
  }

  #[test]
  fn unknown_jwks_kids_do_not_trigger_a_fetch_per_request() {
    let fresh_cache = WadoJwksCache {
      keys_by_id: HashMap::from([("known".to_string(), None)]),
      refreshed_at: Instant::now(),
    };
    assert!(!should_refresh_jwks(Some(&fresh_cache), "unknown", 300));
    assert!(!should_refresh_jwks(Some(&fresh_cache), "known", 300));
    assert!(should_refresh_jwks(Some(&fresh_cache), "unknown", 0));
    assert!(should_refresh_jwks(None, "unknown", 300));

    let stale_unknown_cache = WadoJwksCache {
      keys_by_id: HashMap::new(),
      refreshed_at: Instant::now() - JWKS_UNKNOWN_KID_REFRESH_INTERVAL,
    };
    assert!(should_refresh_jwks(Some(&stale_unknown_cache), "unknown", 300));
  }

  #[test]
  fn authenticated_runtime_never_falls_back_to_legacy_scope() {
    let runtime = WadoRuntimeConfig {
      settings: Arc::new(test_server_config()),
      storage_buckets: Arc::new(HashMap::new()),
      manifest_store: WadoManifestStore::Disabled,
      disabled_projects: Arc::new(RwLock::new(HashSet::new())),
      auth_verifier: Some(Arc::new(
        WadoJwtVerifier::new(WadoAuthConfig {
          jwks_url: "https://identity.example.test/keys".to_string(),
          issuer: "https://identity.example.test".to_string(),
          audience: "wado-api".to_string(),
          project_claim: None,
          token_type_claim: "token_use".to_string(),
          token_type_value: "access".to_string(),
          scope_claim: None,
          required_scope: None,
          allowed_algorithms: None,
          jwks_cache_seconds: None,
          jwks_timeout_seconds: None,
          clock_skew_seconds: None,
        })
        .unwrap(),
      )),
    };

    let missing_token = WADO_RUNTIME.block_on(runtime.snapshot_for_request(None, None));
    let missing_token_error = match missing_token {
      Err(error) => error,
      Ok(_) => panic!("expected tokenless request to be rejected"),
    };
    assert_eq!(
      missing_token_error.find::<WadoAuthFailure>().unwrap().status,
      StatusCode::UNAUTHORIZED
    );
    let unscoped_request =
      WADO_RUNTIME.block_on(runtime.snapshot_for_request(Some("project-a".to_string()), None));
    let unscoped_error = match unscoped_request {
      Err(error) => error,
      Ok(_) => panic!("expected request without a token to be rejected"),
    };
    assert_eq!(
      unscoped_error.find::<WadoAuthFailure>().unwrap().status,
      StatusCode::UNAUTHORIZED
    );
  }

  #[tokio::test]
  async fn signed_jwt_retrieves_metadata_through_project_route() {
    use tokio::io::AsyncWriteExt;

    let verifier = Arc::new(WadoJwtVerifier::new(WadoAuthConfig {
      jwks_url: "https://identity.example.test/keys".to_string(),
      issuer: "https://identity.example.test".to_string(),
      audience: "wado-api".to_string(),
      project_claim: Some("projects".to_string()),
      token_type_claim: "token_use".to_string(),
      token_type_value: "access".to_string(),
      scope_claim: Some("scope".to_string()),
      required_scope: Some("dicom.read".to_string()),
      allowed_algorithms: None,
      jwks_cache_seconds: None,
      jwks_timeout_seconds: None,
      clock_skew_seconds: None,
    }).unwrap());
    let jwk: Jwk = serde_json::from_value(serde_json::json!({
      "kty": "RSA",
      "kid": "wado-test-key",
      "alg": "RS256",
      "use": "sig",
      "n": "yRE6rHuNR0QbHO3H3Kt2pOKGVhQqGZXInOduQNxXzuKlvQTLUTv4l4sggh5_CYYi_cvI-SXVT9kPWSKXxJXBXd_4LkvcPuUakBoAkfh-eiFVMh2VrUyWyj3MFl0HTVF9KwRXLAcwkREiS3npThHRyIxuy0ZMeZfxVL5arMhw1SRELB8HoGfG_AtH89BIE9jDBHZ9dLelK9a184zAf8LwoPLxvJb3Il5nncqPcSfKDDodMFBIMc4lQzDKL5gvmiXLXB1AGLm8KBjfE8s3L5xqi-yUod-j8MtvIj812dkS4QMiRVN_by2h3ZY8LYVGrqZXZTcgn2ujn8uKjXLZVD5TdQ",
      "e": "AQAB"
    })).unwrap();
    *verifier.cache.write().await = Some(WadoJwksCache {
      keys_by_id: HashMap::from([("wado-test-key".to_string(), Some(jwk))]),
      refreshed_at: Instant::now(),
    });
    let study_uid = "1.2.3";
    let series_uid = "1.2.3.4";
    let instance_uid = "1.2.3.4.5";
    let mut entry = manifest_entry("opaque/project-a-instance");
    entry.project_id = Some("project-a".to_string());
    let manifest = WadoManifestIndex::build(
      vec![entry],
      &HashSet::from(["project-store".to_string()]),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s3_address = listener.local_addr().unwrap();
    let s3_response = include_bytes!("../../__test__/fixtures/test.dcm").to_vec();
    let s3_stub = tokio::spawn(async move {
      let (mut stream, _) = listener.accept().await.unwrap();
      let mut request = Vec::new();
      let mut chunk = [0; 1024];
      loop {
        let bytes_read = tokio::io::AsyncReadExt::read(&mut stream, &mut chunk)
          .await
          .unwrap();
        if bytes_read == 0 {
          break;
        }
        request.extend_from_slice(&chunk[..bytes_read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
          break;
        }
      }
      assert!(String::from_utf8_lossy(&request).contains("versionId=revision-version"));
      let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        s3_response.len()
      );
      stream.write_all(headers.as_bytes()).await.unwrap();
      stream.write_all(&s3_response).await.unwrap();
    });
    let bucket = crate::utils::s3::build_s3_bucket(&crate::utils::S3Config {
      bucket: "test-bucket".to_string(),
      access_key: "test-access-key".to_string(),
      secret_key: "test-secret-key".to_string(),
      endpoint: Some(format!("http://{s3_address}")),
    });
    let storage_buckets = Arc::new(HashMap::from([("project-store".to_string(), bucket)]));
    let manifest_store =
      WadoManifestStore::Memory(Arc::new(RwLock::new(Arc::new(manifest))));
    let disabled_projects = Arc::new(RwLock::new(HashSet::new()));
    let server = WadoServer {
      port: 0,
      bind_address: "127.0.0.1".parse().unwrap(),
      config: test_server_config(),
      manifest_loaded: AtomicBool::new(true),
      ingest_batch_count: AtomicU64::new(0),
      started: AtomicBool::new(true),
      manifest_ingest_lock: tokio::sync::Mutex::new(()),
      disabled_projects: disabled_projects.clone(),
      storage_ids: HashSet::from(["project-store".to_string()]),
      s3_buckets: storage_buckets.clone(),
      manifest_store: manifest_store.clone(),
      shutdown_tx: None,
    };
    let runtime = Arc::new(WadoRuntimeConfig {
      settings: Arc::new(test_server_config()),
      storage_buckets,
      manifest_store,
      auth_verifier: Some(verifier),
      disabled_projects,
    });
    let route = retrieve_instance_metadata_route(runtime).recover(handle_rejection);
    let route_path = format!(
      "/wado/project-a/studies/{study_uid}/series/{series_uid}/instances/{instance_uid}/metadata"
    );

    let missing_token = warp::test::request()
      .path(&route_path)
      .reply(&route)
      .await;
    assert_eq!(missing_token.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(missing_token.headers().get("www-authenticate").unwrap(), "Bearer");

    let now = std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .unwrap()
      .as_secs();
    let token_for = |projects: Vec<&str>| {
      let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
      header.kid = Some("wado-test-key".to_string());
      jsonwebtoken::encode(
        &header,
        &serde_json::json!({
          "iss": "https://identity.example.test",
          "aud": "wado-api",
          "exp": now + 60,
          "token_use": "access",
          "projects": projects,
          "scope": "openid dicom.read"
        }),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("test-fixtures/wado-test-private.pem"))
          .unwrap(),
      )
      .unwrap()
    };
    let valid_token = token_for(vec!["project-a"]);
    let authorized = warp::test::request()
      .path(&route_path)
      .header("authorization", format!("Bearer {valid_token}"))
      .reply(&route)
      .await;
    assert_eq!(authorized.status(), StatusCode::OK);
    assert_eq!(authorized.headers().get("content-type").unwrap(), "application/dicom+json");
    let metadata: serde_json::Value = serde_json::from_slice(authorized.body()).unwrap();
    assert_eq!(metadata.as_array().unwrap().len(), 1);
    s3_stub.await.unwrap();
    let health = server.get_health_status();
    assert!(health.live);
    assert!(health.ready);

    server
      .set_project_enabled("project-a".to_string(), false)
      .unwrap();
    let disabled_metrics = server
      .get_project_manifest_metrics("project-a".to_string())
      .await
      .unwrap();
    assert!(!disabled_metrics.enabled);
    assert!(!disabled_metrics.ready);
    let disabled_request = warp::test::request()
      .path(&route_path)
      .header("authorization", format!("Bearer {valid_token}"))
      .reply(&route)
      .await;
    assert_eq!(disabled_request.status(), StatusCode::NOT_FOUND);

    server
      .set_project_enabled("project-a".to_string(), true)
      .unwrap();
    let reenabled_metrics = server
      .get_project_manifest_metrics("project-a".to_string())
      .await
      .unwrap();
    assert!(reenabled_metrics.enabled);
    assert!(reenabled_metrics.ready);

    let other_project_token = token_for(vec!["project-a"]);
    let forbidden = warp::test::request()
      .path(&route_path.replace("project-a", "project-b"))
      .header("authorization", format!("Bearer {other_project_token}"))
      .reply(&route)
      .await;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
  }

  #[test]
  fn manifest_rejects_duplicate_uid_tuples_and_unknown_storages() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    assert!(WadoManifestIndex::build(
      vec![manifest_entry("first"), manifest_entry("second")],
      &storage_ids,
    )
    .is_err());

    let mut unknown_storage = manifest_entry("opaque/key");
    unknown_storage.object.storage_id = "unregistered".to_string();
    assert!(WadoManifestIndex::build(vec![unknown_storage], &storage_ids).is_err());
  }

  #[test]
  fn request_snapshot_keeps_old_manifest_during_atomic_replacement() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let old_index =
      Arc::new(WadoManifestIndex::build(vec![manifest_entry("opaque/old")], &storage_ids).unwrap());
    let new_index =
      Arc::new(WadoManifestIndex::build(vec![manifest_entry("opaque/new")], &storage_ids).unwrap());
    let manifest = WadoManifestStore::Memory(Arc::new(RwLock::new(old_index)));
    let runtime = WadoRuntimeConfig {
      settings: Arc::new(test_server_config()),
      storage_buckets: Arc::new(HashMap::new()),
      manifest_store: manifest.clone(),
      auth_verifier: None,
      disabled_projects: Arc::new(RwLock::new(HashSet::new())),
    };

    let request_snapshot = runtime.snapshot();
    if let WadoManifestStore::Memory(index) = &manifest {
      *index.write().unwrap() = new_index;
    }
    let next_request = runtime.snapshot();
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );
    let legacy_key = (String::new(), uid);

    assert_eq!(
      match &request_snapshot.manifest {
        WadoManifestSnapshot::Memory(index) => index.instances[&legacy_key].object_key.as_str(),
        _ => panic!("expected memory manifest snapshot"),
      },
      "opaque/old"
    );
    assert_eq!(
      match &next_request.manifest {
        WadoManifestSnapshot::Memory(index) => index.instances[&legacy_key].object_key.as_str(),
        _ => panic!("expected memory manifest snapshot"),
      },
      "opaque/new"
    );
  }

  #[test]
  fn sqlite_manifest_replacement_overwrites_deletes_and_rolls_back_on_invalid_input() {
    let connection = Arc::new(SqliteManifestDb::open(":memory:").unwrap());
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let mut removed_entry = manifest_entry("opaque/removed");
    removed_entry.sop_instance_uid = "1.2.3.4.6".to_string();

    ingest_sqlite_manifest(
      &connection,
      vec![manifest_entry("opaque/old"), removed_entry],
      &storage_ids,
      true,
    )
    .unwrap();
    ingest_sqlite_manifest(
      &connection,
      vec![manifest_entry("opaque/new")],
      &storage_ids,
      false,
    )
    .unwrap();

    let snapshot = WadoManifestSnapshot::Sqlite(connection.clone());
    let updated = WADO_RUNTIME
      .block_on(snapshot.get(String::new(), (
        "1.2.3".to_string(),
        "1.2.3.4".to_string(),
        "1.2.3.4.5".to_string(),
      )))
      .unwrap()
      .unwrap();
    assert_eq!(updated.object_key, "opaque/new");
    assert!(WADO_RUNTIME
      .block_on(snapshot.get(String::new(), (
        "1.2.3".to_string(),
        "1.2.3.4".to_string(),
        "1.2.3.4.6".to_string(),
      )))
      .unwrap()
      .is_some());

    ingest_sqlite_manifest(
      &connection,
      vec![manifest_entry("opaque/final")],
      &storage_ids,
      true,
    )
    .unwrap();
    assert!(WADO_RUNTIME
      .block_on(snapshot.get(String::new(), (
        "1.2.3".to_string(),
        "1.2.3.4".to_string(),
        "1.2.3.4.6".to_string(),
      )))
      .unwrap()
      .is_none());

    assert!(ingest_sqlite_manifest(
      &connection,
      vec![
        manifest_entry("opaque/bad-1"),
        manifest_entry("opaque/bad-2")
      ],
      &storage_ids,
      false,
    )
    .is_err());
    let unchanged = WADO_RUNTIME
      .block_on(snapshot.get(String::new(), (
        "1.2.3".to_string(),
        "1.2.3.4".to_string(),
        "1.2.3.4.5".to_string(),
      )))
      .unwrap()
      .unwrap();
    assert_eq!(unchanged.object_key, "opaque/final");
  }

  #[test]
  fn sqlite_manifest_scopes_identical_uids_to_different_projects() {
    let connection = Arc::new(SqliteManifestDb::open(":memory:").unwrap());
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let mut project_a = manifest_entry("opaque/project-a-instance");
    project_a.project_id = Some("project-a".to_string());
    let mut project_b = manifest_entry("opaque/project-b-instance");
    project_b.project_id = Some("project-b".to_string());

    ingest_sqlite_manifest(&connection, vec![project_a, project_b], &storage_ids, true).unwrap();
    let snapshot = WadoManifestSnapshot::Sqlite(connection);
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );

    let project_a_entry = WADO_RUNTIME
      .block_on(snapshot.get("project-a".to_string(), uid.clone()))
      .unwrap()
      .unwrap();
    let project_b_entry = WADO_RUNTIME
      .block_on(snapshot.get("project-b".to_string(), uid.clone()))
      .unwrap()
      .unwrap();
    assert_eq!(project_a_entry.object_key, "opaque/project-a-instance");
    assert_eq!(project_b_entry.object_key, "opaque/project-b-instance");
    assert!(WADO_RUNTIME
      .block_on(snapshot.get("project-c".to_string(), uid))
      .unwrap()
      .is_none());
  }

  #[test]
  fn sqlite_replace_all_only_replaces_the_selected_project() {
    let connection = Arc::new(SqliteManifestDb::open(":memory:").unwrap());
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let mut project_a = manifest_entry("opaque/project-a-old");
    project_a.project_id = Some("project-a".to_string());
    let mut project_b = manifest_entry("opaque/project-b-old");
    project_b.project_id = Some("project-b".to_string());
    ingest_sqlite_manifest(&connection, vec![project_a, project_b], &storage_ids, true).unwrap();

    let mut project_a_replacement = manifest_entry("opaque/project-a-new");
    project_a_replacement.project_id = Some("project-a".to_string());
    ingest_sqlite_manifest_for_project(
      &connection,
      vec![project_a_replacement],
      &storage_ids,
      true,
      Some("project-a"),
    )
    .unwrap();
    let snapshot = WadoManifestSnapshot::Sqlite(connection);
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );

    assert_eq!(
      WADO_RUNTIME
        .block_on(snapshot.get("project-a".to_string(), uid.clone()))
        .unwrap()
        .unwrap()
        .object_key,
      "opaque/project-a-new"
    );
    assert_eq!(
      WADO_RUNTIME
        .block_on(snapshot.get("project-b".to_string(), uid))
        .unwrap()
        .unwrap()
        .object_key,
      "opaque/project-b-old"
    );
  }

  #[test]
  fn sqlite_manifest_migrates_legacy_entries_into_the_default_scope() {
    let path = std::env::temp_dir().join(format!("wado-manifest-{}.sqlite", uuid::Uuid::new_v4()));
    let legacy = rusqlite::Connection::open(&path).unwrap();
    legacy
      .execute_batch(
        "CREATE TABLE wado_manifest (
           study_uid TEXT NOT NULL,
           series_uid TEXT NOT NULL,
           sop_uid TEXT NOT NULL,
           storage_id TEXT NOT NULL,
           object_key TEXT NOT NULL,
           version_id TEXT,
           PRIMARY KEY (study_uid, series_uid, sop_uid)
         ) WITHOUT ROWID;
         INSERT INTO wado_manifest VALUES (
           '1.2.3', '1.2.3.4', '1.2.3.4.5', 'project-store', 'opaque/legacy', NULL
         );",
      )
      .unwrap();
    drop(legacy);

    let connection = Arc::new(SqliteManifestDb::open(path.to_str().unwrap()).unwrap());
    assert!(connection.schema_has_table("wado_manifest"));
    assert!(!connection.schema_has_table("wado_manifest_v2"));
    assert!(connection.migration_applied(2));
    assert!(connection.migration_applied(3));
    let snapshot = WadoManifestSnapshot::Sqlite(connection);
    let uid = (
      "1.2.3".to_string(),
      "1.2.3.4".to_string(),
      "1.2.3.4.5".to_string(),
    );

    let entry = WADO_RUNTIME
      .block_on(snapshot.get(String::new(), uid.clone()))
      .unwrap()
      .unwrap();
    assert_eq!(entry.object_key, "opaque/legacy");
    assert!(WADO_RUNTIME
      .block_on(snapshot.get("project-a".to_string(), uid))
      .unwrap()
      .is_none());
    let _ = std::fs::remove_file(path);
  }

  #[tokio::test]
  async fn project_manifest_metrics_are_scoped_for_memory_and_sqlite() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let mut project_a_first = manifest_entry("opaque/project-a-first");
    project_a_first.project_id = Some("project-a".to_string());
    let mut project_a_second = manifest_entry("opaque/project-a-second");
    project_a_second.project_id = Some("project-a".to_string());
    project_a_second.series_instance_uid = "1.2.3.5".to_string();
    project_a_second.sop_instance_uid = "1.2.3.5.1".to_string();
    let mut project_b = manifest_entry("opaque/project-b");
    project_b.project_id = Some("project-b".to_string());
    let entries = vec![project_a_first, project_a_second, project_b];

    let index = WadoManifestIndex::build(entries.clone(), &storage_ids).unwrap();
    let server = WadoServer {
      port: 0,
      bind_address: "127.0.0.1".parse().unwrap(),
      config: test_server_config(),
      manifest_loaded: AtomicBool::new(true),
      ingest_batch_count: AtomicU64::new(0),
      started: AtomicBool::new(false),
      manifest_ingest_lock: tokio::sync::Mutex::new(()),
      disabled_projects: Arc::new(RwLock::new(HashSet::new())),
      storage_ids: storage_ids.clone(),
      s3_buckets: Arc::new(HashMap::new()),
      manifest_store: WadoManifestStore::Memory(Arc::new(RwLock::new(Arc::new(index)))),
      shutdown_tx: None,
    };

    let project_a = server
      .get_project_manifest_metrics("project-a".to_string())
      .await
      .unwrap();
    assert_eq!((project_a.study_count, project_a.series_count, project_a.instance_count), (1.0, 2.0, 2.0));
    let project_b = server
      .get_project_manifest_metrics("project-b".to_string())
      .await
      .unwrap();
    assert_eq!((project_b.study_count, project_b.series_count, project_b.instance_count), (1.0, 1.0, 1.0));
    let unknown_project = server
      .get_project_manifest_metrics("project-c".to_string())
      .await
      .unwrap();
    assert_eq!((unknown_project.study_count, unknown_project.series_count, unknown_project.instance_count), (0.0, 0.0, 0.0));

    let global = server.get_manifest_metrics().await.unwrap();
    assert_eq!((global.study_count, global.series_count, global.instance_count), (2.0, 3.0, 3.0));

    let sqlite = Arc::new(SqliteManifestDb::open(":memory:").unwrap());
    ingest_sqlite_manifest(&sqlite, entries, &storage_ids, true).unwrap();
    let sqlite_metrics = WadoManifestSnapshot::Sqlite(sqlite)
      .metrics_for_project("project-a")
      .await
      .unwrap();
    assert_eq!(sqlite_metrics, (1.0, 2.0, 2.0));
  }

  #[test]
  fn health_readiness_tracks_listener_lifecycle() {
    let mut server = WadoServer {
      port: 0,
      bind_address: "127.0.0.1".parse().unwrap(),
      config: test_server_config(),
      manifest_loaded: AtomicBool::new(true),
      ingest_batch_count: AtomicU64::new(0),
      started: AtomicBool::new(false),
      manifest_ingest_lock: tokio::sync::Mutex::new(()),
      disabled_projects: Arc::new(RwLock::new(HashSet::new())),
      storage_ids: HashSet::new(),
      s3_buckets: Arc::new(HashMap::new()),
      manifest_store: WadoManifestStore::Memory(Arc::new(RwLock::new(Arc::new(
        WadoManifestIndex::default(),
      )))),
      shutdown_tx: None,
    };

    let before_start = server.get_health_status();
    assert!(before_start.live);
    assert!(!before_start.ready);
    server.start().unwrap();
    let running = server.get_health_status();
    assert!(running.live);
    assert!(running.ready);

    server.stop().unwrap();
    let stopped = server.get_health_status();
    assert!(stopped.live);
    assert!(!stopped.ready);
  }

  #[test]
  fn first_sqlite_server_batch_preserves_existing_catalog_entries() {
    let storage_ids = HashSet::from(["project-store".to_string()]);
    let connection = Arc::new(SqliteManifestDb::open(":memory:").unwrap());
    ingest_sqlite_manifest(
      &connection,
      vec![manifest_entry("opaque/existing")],
      &storage_ids,
      true,
    )
    .unwrap();

    let mut config = test_server_config();
    config.s3_storages = Some(vec![WadoS3Storage {
      storage_id: "project-store".to_string(),
      config: crate::utils::S3Config {
        bucket: "test-bucket".to_string(),
        access_key: "test-access-key".to_string(),
        secret_key: "test-secret-key".to_string(),
        endpoint: Some("http://127.0.0.1:9000".to_string()),
      },
    }]);
    let server = WadoServer {
      port: 0,
      bind_address: "127.0.0.1".parse().unwrap(),
      config,
      manifest_loaded: AtomicBool::new(false),
      ingest_batch_count: AtomicU64::new(0),
      started: AtomicBool::new(false),
      manifest_ingest_lock: tokio::sync::Mutex::new(()),
      disabled_projects: Arc::new(RwLock::new(HashSet::new())),
      storage_ids,
      s3_buckets: Arc::new(HashMap::new()),
      manifest_store: WadoManifestStore::Sqlite(connection),
      shutdown_tx: None,
    };

    let mut new_entry = manifest_entry("opaque/new");
    new_entry.sop_instance_uid = "1.2.3.4.6".to_string();
    WADO_RUNTIME
      .block_on(server.ingest_manifest(vec![new_entry], None))
      .unwrap();
    let metrics = WADO_RUNTIME
      .block_on(server.get_manifest_metrics())
      .unwrap();
    assert_eq!(metrics.instance_count, 2.0);
    assert_eq!(metrics.ingest_batch_count, 1.0);
  }

  #[tokio::test]
  async fn resolver_miss_does_not_fall_back_to_uid_derived_s3_key() {
    let config = Arc::new(WadoRequestConfig {
      settings: Arc::new(test_server_config()),
      storage_buckets: Arc::new(HashMap::new()),
      manifest: WadoManifestSnapshot::Memory(Arc::new(WadoManifestIndex::default())),
      project_id: String::new(),
    });

    let error = load_dicom_file("1.2.3", "1.2.3.4", "1.2.3.4.5", config)
      .await
      .unwrap_err();

    assert_eq!(error, "DICOM instance not found");
  }
}
