//! Minimal zero-SDK AWS SigV4 S3/Cloudflare R2 client built on `ureq` + `sha2` + `hmac`.
//!
//! Designed to stay well inside Cloudflare R2's $0 free tier:
//! - Idle polling uses `GET` with `If-None-Match` (Class B, 10M free/mo), NOT `ListObjectsV2` (Class A).

use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct BucketConfig {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

#[derive(Debug, Clone)]
pub enum GetObjectOutcome {
    Found { body: Vec<u8>, etag: Option<String> },
    NotModified,
    NotFound,
}

impl BucketConfig {
    /// Load S3/R2 config with clear precedence:
    /// 1. Explicit `--rclone-config` + `--rclone-remote` (if provided)
    /// 2. Explicit `--bucket-config` file (key=value / INI format, `0600`)
    /// 3. Default `~/.config/gemini-desktop-acp/bucket.conf` (if exists)
    /// 4. Environment variables (`GEMINI_ACP_S3_*` or `S3_*`)
    pub fn load(
        config_file: Option<&Path>,
        rclone_config: Option<&Path>,
        rclone_remote: Option<&str>,
        bucket_override: Option<&str>,
        prefix_override: Option<&str>,
    ) -> Result<Self, String> {
        let mut endpoint = String::new();
        let mut bucket = String::new();
        let mut prefix = String::from("gemini-desktop-acp/");
        let mut region = String::from("auto");
        let mut access_key_id = String::new();
        let mut secret_access_key = String::new();

        // 1. Default or explicit config file
        let default_conf = dirs_config_path();
        let conf_to_read = config_file.or_else(|| {
            if default_conf.is_file() {
                Some(default_conf.as_path())
            } else {
                None
            }
        });
        if let Some(p) = conf_to_read {
            let kv = parse_ini_section(p, None)?;
            if let Some(v) = kv.get("endpoint") {
                endpoint = v.clone();
            }
            if let Some(v) = kv.get("bucket") {
                bucket = v.clone();
            }
            if let Some(v) = kv.get("prefix") {
                prefix = v.clone();
            }
            if let Some(v) = kv.get("region") {
                region = v.clone();
            }
            if let Some(v) = kv.get("access_key_id") {
                access_key_id = v.clone();
            }
            if let Some(v) = kv.get("secret_access_key") {
                secret_access_key = v.clone();
            }
            // Optional indirection to an existing rclone.conf section
            if let (Some(rc_path), Some(rc_remote)) = (kv.get("rclone_config"), kv.get("rclone_remote")) {
                let rkv = parse_ini_section(Path::new(rc_path), Some(rc_remote))?;
                if endpoint.is_empty() {
                    if let Some(v) = rkv.get("endpoint") {
                        endpoint = v.clone();
                    }
                }
                if access_key_id.is_empty() {
                    if let Some(v) = rkv.get("access_key_id") {
                        access_key_id = v.clone();
                    }
                }
                if secret_access_key.is_empty() {
                    if let Some(v) = rkv.get("secret_access_key") {
                        secret_access_key = v.clone();
                    }
                }
                if let Some(v) = rkv.get("region") {
                    if !v.is_empty() {
                        region = v.clone();
                    }
                }
            }
        }

        // 2. Explicit CLI rclone flags
        if let (Some(rc_path), Some(rc_remote)) = (rclone_config, rclone_remote) {
            let rkv = parse_ini_section(rc_path, Some(rc_remote))?;
            if let Some(v) = rkv.get("endpoint") {
                endpoint = v.clone();
            }
            if let Some(v) = rkv.get("access_key_id") {
                access_key_id = v.clone();
            }
            if let Some(v) = rkv.get("secret_access_key") {
                secret_access_key = v.clone();
            }
            if let Some(v) = rkv.get("region") {
                if !v.is_empty() {
                    region = v.clone();
                }
            }
        }

        // 3. Environment variable overrides
        for (target, keys) in [
            (&mut endpoint, &["GEMINI_ACP_S3_ENDPOINT", "S3_ENDPOINT"][..]),
            (&mut bucket, &["GEMINI_ACP_S3_BUCKET", "S3_BUCKET"][..]),
            (&mut prefix, &["GEMINI_ACP_S3_PREFIX", "S3_PREFIX"][..]),
            (&mut region, &["GEMINI_ACP_S3_REGION", "S3_REGION"][..]),
            (
                &mut access_key_id,
                &["GEMINI_ACP_S3_ACCESS_KEY_ID", "AWS_ACCESS_KEY_ID"][..],
            ),
            (
                &mut secret_access_key,
                &["GEMINI_ACP_S3_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"][..],
            ),
        ] {
            for k in keys {
                if let Ok(val) = env::var(k) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        *target = trimmed.to_string();
                        break;
                    }
                }
            }
        }

        if let Some(b) = bucket_override {
            if !b.trim().is_empty() {
                bucket = b.trim().to_string();
            }
        }
        if let Some(p) = prefix_override {
            if !p.trim().is_empty() {
                prefix = p.trim().to_string();
            }
        }

        endpoint = endpoint.trim_end_matches('/').to_string();
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        prefix = prefix.trim_start_matches('/').to_string();

        if endpoint.is_empty() {
            return Err("missing S3/R2 endpoint (set GEMINI_ACP_S3_ENDPOINT or bucket.conf)".into());
        }
        if bucket.is_empty() {
            return Err("missing S3/R2 bucket name (set --bucket, GEMINI_ACP_S3_BUCKET, or bucket.conf)".into());
        }
        if access_key_id.is_empty() || secret_access_key.is_empty() {
            return Err("missing S3/R2 access_key_id / secret_access_key".into());
        }

        Ok(Self {
            endpoint,
            bucket,
            prefix,
            region,
            access_key_id,
            secret_access_key,
        })
    }

    pub fn full_key(&self, rel_key: &str) -> String {
        let rel = rel_key.trim_start_matches('/');
        if self.prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{}{}", self.prefix, rel)
        }
    }
}

pub fn dirs_config_path() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/gemini-desktop-acp/bucket.conf")
}

/// Minimal INI/key=value parser supporting both flat files and `[section]` (rclone.conf).
pub fn parse_ini_section(path: &Path, wanted_section: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
    let mut map = BTreeMap::new();
    let mut current_section: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = Some(line[1..line.len() - 1].trim().to_string());
            continue;
        }
        let matches = match wanted_section {
            Some(want) => current_section.as_deref() == Some(want),
            None => current_section.is_none(),
        };
        if !matches {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(key, val);
        }
    }

    if let Some(want) = wanted_section {
        if map.is_empty() {
            return Err(format!("section [{want}] not found in {}", path.display()));
        }
    }
    Ok(map)
}

pub struct S3Client {
    cfg: BucketConfig,
    agent: ureq::Agent,
    host: String,
}

impl S3Client {
    pub fn new(cfg: BucketConfig) -> Result<Self, String> {
        let host = extract_host(&cfg.endpoint)?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .user_agent("gemini-desktop-acp/0.1")
            .build();
        Ok(Self { cfg, agent, host })
    }

    pub fn config(&self) -> &BucketConfig {
        &self.cfg
    }

    pub fn get_object(&self, rel_key: &str, if_none_match: Option<&str>) -> Result<GetObjectOutcome, String> {
        let key = self.cfg.full_key(rel_key);
        let uri_path = format!("/{}/{}", encode_uri_segment(&self.cfg.bucket), encode_uri_path(&key));
        let url = format!("{}{}", self.cfg.endpoint, uri_path);

        let mut extra = BTreeMap::new();
        if let Some(etag) = if_none_match {
            extra.insert("if-none-match".to_string(), etag.to_string());
        }
        let headers = self.sign("GET", &uri_path, "", b"", &extra);

        let mut req = self.agent.get(&url);
        for (k, v) in &headers {
            req = req.set(k, v);
        }

        match req.call() {
            Ok(resp) => {
                let etag = resp.header("etag").map(|s| s.to_string());
                let mut body = Vec::new();
                resp.into_reader()
                    .read_to_end(&mut body)
                    .map_err(|e| format!("read S3 response {key}: {e}"))?;
                Ok(GetObjectOutcome::Found { body, etag })
            }
            Err(ureq::Error::Status(304, _)) => Ok(GetObjectOutcome::NotModified),
            Err(ureq::Error::Status(404, _)) => Ok(GetObjectOutcome::NotFound),
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                Err(format!("S3 GET {key} failed (HTTP {code}): {}", truncate(&body, 240)))
            }
            Err(ureq::Error::Transport(e)) => Err(format!("S3 GET {key} transport error: {e}")),
        }
    }

    pub fn get_json<T: serde::de::DeserializeOwned>(&self, rel_key: &str) -> Result<Option<T>, String> {
        match self.get_object(rel_key, None)? {
            GetObjectOutcome::Found { body, .. } => {
                let val = serde_json::from_slice(&body)
                    .map_err(|e| format!("parse JSON {rel_key}: {e}"))?;
                Ok(Some(val))
            }
            GetObjectOutcome::NotFound | GetObjectOutcome::NotModified => Ok(None),
        }
    }

    pub fn put_object(&self, rel_key: &str, body: &[u8], content_type: &str) -> Result<Option<String>, String> {
        let key = self.cfg.full_key(rel_key);
        let uri_path = format!("/{}/{}", encode_uri_segment(&self.cfg.bucket), encode_uri_path(&key));
        let url = format!("{}{}", self.cfg.endpoint, uri_path);

        let mut extra = BTreeMap::new();
        extra.insert("content-type".to_string(), content_type.to_string());
        let headers = self.sign("PUT", &uri_path, "", body, &extra);

        let mut req = self.agent.put(&url);
        for (k, v) in &headers {
            req = req.set(k, v);
        }

        match req.send_bytes(body) {
            Ok(resp) => Ok(resp.header("etag").map(|s| s.to_string())),
            Err(ureq::Error::Status(code, resp)) => {
                let msg = resp.into_string().unwrap_or_default();
                Err(format!("S3 PUT {key} failed (HTTP {code}): {}", truncate(&msg, 240)))
            }
            Err(ureq::Error::Transport(e)) => Err(format!("S3 PUT {key} transport error: {e}")),
        }
    }

    pub fn put_json<T: serde::Serialize>(&self, rel_key: &str, value: &T) -> Result<Option<String>, String> {
        let bytes = serde_json::to_vec(value).map_err(|e| format!("serialize {rel_key}: {e}"))?;
        self.put_object(rel_key, &bytes, "application/json; charset=utf-8")
    }

    pub fn delete_object(&self, rel_key: &str) -> Result<(), String> {
        let key = self.cfg.full_key(rel_key);
        let uri_path = format!("/{}/{}", encode_uri_segment(&self.cfg.bucket), encode_uri_path(&key));
        let url = format!("{}{}", self.cfg.endpoint, uri_path);

        let headers = self.sign("DELETE", &uri_path, "", b"", &BTreeMap::new());
        let mut req = self.agent.delete(&url);
        for (k, v) in &headers {
            req = req.set(k, v);
        }

        match req.call() {
            Ok(_) | Err(ureq::Error::Status(404, _)) => Ok(()),
            Err(ureq::Error::Status(code, resp)) => {
                let msg = resp.into_string().unwrap_or_default();
                Err(format!("S3 DELETE {key} failed (HTTP {code}): {}", truncate(&msg, 240)))
            }
            Err(ureq::Error::Transport(e)) => Err(format!("S3 DELETE {key} transport error: {e}")),
        }
    }

    fn sign(
        &self,
        method: &str,
        canonical_uri: &str,
        canonical_query: &str,
        payload: &[u8],
        extra_headers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_hash = sha256_hex(payload);

        let mut canonical_headers = BTreeMap::new();
        canonical_headers.insert("host".to_string(), self.host.clone());
        canonical_headers.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
        canonical_headers.insert("x-amz-date".to_string(), amz_date.clone());
        for (k, v) in extra_headers {
            canonical_headers.insert(k.to_ascii_lowercase(), v.trim().to_string());
        }

        let mut canonical_header_str = String::new();
        let mut signed_headers_vec = Vec::with_capacity(canonical_headers.len());
        for (k, v) in &canonical_headers {
            canonical_header_str.push_str(k);
            canonical_header_str.push(':');
            canonical_header_str.push_str(v);
            canonical_header_str.push('\n');
            signed_headers_vec.push(k.as_str());
        }
        let signed_headers = signed_headers_vec.join(";");

        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_header_str}\n{signed_headers}\n{payload_hash}"
        );
        let credential_scope = format!("{date_stamp}/{}/s3/aws4_request", self.cfg.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );

        let k_date = hmac_sha256(format!("AWS4{}", self.cfg.secret_access_key).as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, self.cfg.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.cfg.access_key_id
        );

        let mut out = BTreeMap::new();
        out.insert("x-amz-date".to_string(), amz_date);
        out.insert("x-amz-content-sha256".to_string(), payload_hash);
        out.insert("Authorization".to_string(), authorization);
        for (k, v) in extra_headers {
            out.insert(k.clone(), v.clone());
        }
        out
    }
}

fn extract_host(endpoint: &str) -> Result<String, String> {
    let stripped = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .ok_or_else(|| format!("S3 endpoint must start with http:// or https://: {endpoint}"))?;
    let host = stripped.split('/').next().unwrap_or("").trim();
    if host.is_empty() {
        return Err(format!("invalid S3 endpoint host: {endpoint}"));
    }
    Ok(host.to_string())
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_lower(&hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn encode_uri_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn encode_uri_path(path: &str) -> String {
    path.split('/')
        .map(encode_uri_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_encode_uri_path() {
        assert_eq!(encode_uri_path("a/b c/d.json"), "a/b%20c/d.json");
    }

    #[test]
    fn test_parse_ini_flat_and_section() {
        let dir = env::temp_dir().join(format!("gda-s3-test-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conf.ini");
        fs::write(
            &path,
            "bucket = my-bucket\nprefix = custom/\n[r2]\nendpoint = https://example.r2.cloudflarestorage.com\naccess_key_id = ak\nsecret_access_key = sk\n",
        )
        .unwrap();
        let flat = parse_ini_section(&path, None).unwrap();
        assert_eq!(flat.get("bucket").map(String::as_str), Some("my-bucket"));
        let sec = parse_ini_section(&path, Some("r2")).unwrap();
        assert_eq!(sec.get("access_key_id").map(String::as_str), Some("ak"));
        let _ = fs::remove_dir_all(&dir);
    }
}
