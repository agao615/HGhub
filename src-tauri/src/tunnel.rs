//! 新版边缘加密通道 `dx150-edge-v1`。
//!
//! 2026-11 上游把 `POST /api/edge/request` 信封换成了四个加密隧道入口：
//! `POST /api/{user|public|dynamic|playback}/request`。每次连接先做
//! ECDH(P-256) 握手，用 HKDF-SHA256 派生双向 AES-256-GCM 密钥，
//! 之后每次调用都是一段加密的 `{ request }`，回包是加密的
//! `{ status, headers, body }`（相当于把 HTTP 请求/响应塞进隧道）。
//!
//! 明文协议见站点 `/static/web/js/edge-api-crypto.js`，这里逐字段对齐。
//!
//! shortcut: 没有实现站点前端的 route 表，按路径形态猜 scope，猜错（400
//! `请求无法处理`）再依次试其余 scope；上游若把 route 表下发成 JSON 可改成直接读表。

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64U},
    Engine,
};
use hkdf::Hkdf;
use once_cell::sync::Lazy;
use p256::{ecdh::EphemeralSecret, elliptic_curve::sec1::ToEncodedPoint, PublicKey};
use rand_core::OsRng;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const PROTO: &str = "dx150-edge-v1";
/// 试探顺序：先按路径猜，再试其余。`public` 最常用放最前。
const SCOPES: [&str; 4] = ["public", "dynamic", "playback", "user"];
/// 会话提前这么多秒作废（上游 expires_at 只有几分钟）
const EXPIRY_MARGIN: i64 = 5;

struct Tunnel {
    host: String,
    scope: &'static str,
    /// HKDF info 前缀，AAD 每包都要带
    info: String,
    kid: String,
    sid: String,
    req_key: [u8; 32],
    res_key: [u8; 32],
    /// server_time - 本地时间
    offset: i64,
    seq: u32,
    expires_at: i64,
}

static SESSIONS: Lazy<Mutex<HashMap<String, Tunnel>>> = Lazy::new(|| Mutex::new(HashMap::new()));

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn decode(s: &Value) -> Result<Vec<u8>, String> {
    let text = s.as_str().ok_or_else(|| "握手字段缺失".to_string())?;
    B64U.decode(text).map_err(|_| "握手字段编码无效".to_string())
}

async fn open(host: &str, scope: &'static str) -> Result<Tunnel, String> {
    let secret = EphemeralSecret::random(&mut OsRng);
    let public = PublicKey::from(&secret);
    let client_pub = B64U.encode(public.to_encoded_point(false).as_bytes());
    let url = format!("{host}/api/{scope}/request");
    let resp = crate::net::client()
        .post(&url)
        .timeout(Duration::from_secs(12))
        .header("Content-Type", "application/json")
        .header("Referer", format!("{host}/"))
        .json(&json!({ "v": 1, "type": "hello", "client_pub": client_pub }))
        .send()
        .await
        .map_err(|e| crate::net::err_text(&e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("加密握手失败 HTTP {status}"));
    }
    let hello: Value = resp.json().await.map_err(|e| e.to_string())?;
    if hello.get("type").and_then(|v| v.as_str()) != Some("hello") {
        return Err("加密握手响应无效".to_string());
    }
    let kid = hello
        .get("kid")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "握手缺少 kid".to_string())?
        .to_string();
    let sid = hello
        .get("sid")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "握手缺少 sid".to_string())?
        .to_string();
    let site = hello
        .get("site")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let server_time = hello
        .get("server_time")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "握手缺少 server_time".to_string())?;
    let expires_at = hello
        .get("expires_at")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "握手缺少 expires_at".to_string())?;

    let peer = PublicKey::from_sec1_bytes(&decode(hello.get("server_pub").unwrap_or(&Value::Null))?)
        .map_err(|_| "握手公钥无效".to_string())?;
    let shared = secret.diffie_hellman(&peer);
    let salt = decode(hello.get("salt").unwrap_or(&Value::Null))?;
    if salt.len() != 32 {
        return Err("握手盐无效".to_string());
    }
    let info = format!("{PROTO}\n{scope}\n{site}\n{kid}\n{sid}");
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared.raw_secret_bytes());
    let mut req_key = [0u8; 32];
    let mut res_key = [0u8; 32];
    hk.expand(format!("{info}\nreq").as_bytes(), &mut req_key)
        .map_err(|_| "密钥派生失败".to_string())?;
    hk.expand(format!("{info}\nres").as_bytes(), &mut res_key)
        .map_err(|_| "密钥派生失败".to_string())?;

    let offset = server_time - now();
    Ok(Tunnel {
        host: host.to_string(),
        scope,
        info,
        kid,
        sid,
        req_key,
        res_key,
        offset,
        seq: 0,
        expires_at: now() + (expires_at - server_time) - EXPIRY_MARGIN,
    })
}

fn aad(info: &str, dir: &str, seq: u32, ts: i64) -> Vec<u8> {
    format!("{info}\n{dir}\n{seq}\n{ts}").into_bytes()
}

impl Tunnel {
    /// 隧道内的一次 HTTP 请求，返回上游的状态码与响应体。
    async fn call(
        &mut self,
        method: &str,
        path: &str,
        body: &str,
        ctype: &str,
        token: Option<&str>,
    ) -> Result<(u16, Vec<u8>), String> {
        self.seq += 1;
        let seq = self.seq;
        let ts = now() + self.offset;
        let mut iv = [0u8; 12];
        iv[8..].copy_from_slice(&seq.to_be_bytes());

        let mut request = json!({
            "method": method,
            "path": path,
            "body": body,
            "content_type": ctype,
        });
        if self.scope != "public" {
            if let Some(t) = token.filter(|t| !t.is_empty()) {
                request["authorization"] = json!(format!("Bearer {t}"));
            }
        }
        let plain = serde_json::to_vec(&json!({ "request": request })).map_err(|e| e.to_string())?;
        let cipher = Aes256Gcm::new_from_slice(&self.req_key).map_err(|_| "密钥无效".to_string())?;
        let nonce = Nonce::from_slice(&iv);
        let aad_req = aad(&self.info, "req", seq, ts);
        let ct = cipher
            .encrypt(nonce, Payload { msg: &plain, aad: &aad_req })
            .map_err(|_| "请求加密失败".to_string())?;

        let url = format!("{}/api/{}/request", self.host, self.scope);
        let resp = crate::net::client()
            .post(&url)
            .timeout(Duration::from_secs(20))
            .header("Content-Type", "application/json")
            .header("Referer", format!("{}/", self.host))
            .json(&json!({
                "v": 1, "type": "call",
                "kid": self.kid, "sid": self.sid,
                "seq": seq, "ts": ts,
                "ciphertext": B64U.encode(&ct),
            }))
            .send()
            .await
            .map_err(|e| crate::net::err_text(&e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("加密接口 HTTP {status}"));
        }
        let out: Value = resp.json().await.map_err(|e| e.to_string())?;
        if out.get("type").and_then(|v| v.as_str()) != Some("result")
            || out.get("sid").and_then(|v| v.as_str()) != Some(self.sid.as_str())
            || out.get("seq").and_then(|v| v.as_u64()) != Some(seq as u64)
        {
            return Err("加密响应不匹配".to_string());
        }
        let buf = out
            .get("ciphertext")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "加密响应缺少正文".to_string())
            .and_then(|s| B64U.decode(s).map_err(|_| "加密响应编码无效".to_string()))?;
        let cipher = Aes256Gcm::new_from_slice(&self.res_key).map_err(|_| "密钥无效".to_string())?;
        let aad_res = aad(&self.info, "res", seq, ts);
        let raw = cipher
            .decrypt(nonce, Payload { msg: &buf, aad: &aad_res })
            .map_err(|_| "响应解密失败".to_string())?;
        let inner: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let code = inner.get("status").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
        let body = inner
            .get("body")
            .and_then(|v| v.as_str())
            .map(|s| B64.decode(s).unwrap_or_default())
            .unwrap_or_default();
        Ok((code, body))
    }
}

/// 路径 → 可能的 scope 顺序。
fn scopes_for(method: &str, path: &str) -> Vec<&'static str> {
    let head = path.split('?').next().unwrap_or(path);
    let segs: Vec<&str> = head.trim_end_matches('/').split('/').collect();
    // /api/videos/{id}、/api/posts/{id}、/api/search* 走 dynamic；列表走 public。
    let is_detail = segs.len() == 4
        && segs.get(1) == Some(&"api")
        && matches!(segs.get(2), Some(&"videos") | Some(&"posts"))
        && segs
            .get(3)
            .is_some_and(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()));
    let guessed = if head.ends_with("/playback") {
        "playback"
    } else if method == "GET" && (head.starts_with("/api/search") || is_detail) {
        "dynamic"
    } else if method == "GET" {
        "public"
    } else {
        "user"
    };
    let mut out = vec![guessed];
    for s in SCOPES {
        if s != guessed {
            out.push(s);
        }
    }
    out
}

async fn take(host: &str, scope: &str) -> Option<Tunnel> {
    let key = format!("{host}|{scope}");
    let mut map = SESSIONS.lock().await;
    match map.remove(&key) {
        Some(t) if t.expires_at > now() && t.seq < 16_000 => Some(t),
        _ => None,
    }
}

async fn put(t: Tunnel) {
    if t.expires_at <= now() {
        return;
    }
    let key = format!("{}|{}", t.host, t.scope);
    SESSIONS.lock().await.insert(key, t);
}

/// 走加密隧道发一次请求，返回 `(上游状态码, 响应体字节)`。
pub async fn request(
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Result<(u16, Vec<u8>), String> {
    let host = crate::net::base();
    let (encoded, ctype) = match body {
        Some(v) => (
            B64.encode(serde_json::to_vec(v).map_err(|e| e.to_string())?),
            "application/json",
        ),
        None => (String::new(), ""),
    };

    let mut last = String::from("加密请求失败");
    for scope in scopes_for(method, path) {
        let mut tunnel = match take(&host, scope).await {
            Some(t) => t,
            None => match open(&host, scope).await {
                Ok(t) => t,
                Err(e) => {
                    last = e;
                    continue;
                }
            },
        };
        match tunnel.call(method, path, &encoded, ctype, token).await {
            Ok((400, ref raw))
                if String::from_utf8_lossy(raw).contains("请求无法处理") =>
            {
                last = "请求无法处理".to_string();
                put(tunnel).await;
                continue;
            }
            Ok((status, raw)) => {
                put(tunnel).await;
                return Ok((status, raw));
            }
            Err(e) => {
                last = e;
            }
        }
    }
    Err(last)
}
