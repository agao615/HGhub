//! 麻豆短剧（第三数据源，国内可直连）。
//!
//! 站点是服务端渲染的 PHP 模板，没有 JSON 接口，只能解析 HTML：
//!
//! * 列表：`GET /` 或 `GET /page/{page}/`，卡片是 `<article class="dm-card">`
//! * 详情：`GET /series/details/{slug}.html`，标题/简介/封面在 h1 与 og:*，
//!   集数用 `?ep=N` 链接的最大值
//! * 播放：`https://madoumgdj.com/play/{id}/{ep}.m3u8`，`{id}` 是 slug 去掉 `-nn` 后缀
//!
//! 媒体不校验 Referer，但不能带外站 Referer（否则 403），已由 net::fetch_bytes 处理。

use crate::net::{client, err_text};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

pub const BASE: &str = "https://madouai.net";
/// 媒体与播放清单所在站
const MEDIA: &str = "https://madoumgdj.com";

static CARD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<article class="dm-card".*?</article>"#).unwrap());
static HREF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"/series/details/([^"]+?)\.html"#).unwrap());
static IMG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:data-src|src)="([^"]+)""#).unwrap());
static TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)dm-card-title[^>]*>.*?<a[^>]*>(.*?)</a>"#).unwrap());
static BADGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)dm-ep-badge[^>]*>\s*([^<]+?)\s*<"#).unwrap());
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    // 只要 <a class="dm-tag ...">标签</a>，否则标题链接也会被当成标签
    Regex::new(r#"<a[^>]*class="dm-tag[^"]*"[^>]*>\s*([^<>]+?)\s*</a>"#).unwrap()
});
static HEAT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"dm-card-heat-text">\s*([^<]+?)\s*<"#).unwrap());
static H1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<h1[^>]*>(.*?)</h1>").unwrap());
static OG_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<meta property="og:title" content="([^"]*)""#).unwrap());
static OG_DESC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<meta property="og:description" content="([^"]*)""#).unwrap());
static OG_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<meta property="og:image" content="([^"]*)""#).unwrap());
static EP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\?ep=(\d+)").unwrap());
static TAG_STRIP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());

/// 卡片 id（数字）→ 详情 slug。列表与详情在同一次会话里顺序发生，
/// 进程内表足够；本源的观看记录不入库，不跨重启。
static IDS: LazyLock<Mutex<HashMap<i64, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// slug（如 `6a5284f70e18e7c330a8d1ec-nn`）→ 53 位内的稳定数字 id。
fn id_of(slug: &str) -> i64 {
    let base = slug.split('-').next().unwrap_or(slug);
    let hex: String = base.chars().take(13).collect();
    i64::from_str_radix(&hex, 16).unwrap_or(0)
}

fn remember(slug: &str) -> i64 {
    let id = id_of(slug);
    if let Ok(mut m) = IDS.lock() {
        m.insert(id, slug.to_string());
    }
    id
}

fn lookup(id: i64) -> Result<String, String> {
    IDS.lock()
        .ok()
        .and_then(|m| m.get(&id).cloned())
        .ok_or_else(|| "请从列表重新进入该剧集".to_string())
}

async fn get_html(path: &str) -> Result<String, String> {
    let url = if path.starts_with("http") {
        path.to_string()
    } else {
        format!("{BASE}{path}")
    };
    let resp = client()
        .get(&url)
        .timeout(Duration::from_secs(20))
        .header("Accept", "text/html,application/xhtml+xml")
        .send()
        .await
        .map_err(|e| err_text(&e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("麻豆接口 HTTP {status}"));
    }
    resp.text().await.map_err(|e| err_text(&e))
}

fn strip_tags(s: &str) -> String {
    TAG_STRIP_RE
        .replace_all(s, "")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

fn abs_url(u: &str) -> String {
    let u = u.trim();
    if u.is_empty() {
        return String::new();
    }
    if u.starts_with("http://") || u.starts_with("https://") {
        return u.to_string();
    }
    if let Some(rest) = u.strip_prefix("//") {
        return format!("https://{rest}");
    }
    if u.starts_with('/') {
        return format!("{BASE}{u}");
    }
    format!("{BASE}/{u}")
}

/// "45.2万热度" → 452000
fn parse_heat(s: &str) -> i64 {
    let t = s.trim_end_matches("热度").trim();
    let (num, mul) = if let Some(v) = t.strip_suffix('万') {
        (v, 10_000f64)
    } else if let Some(v) = t.strip_suffix('亿') {
        (v, 100_000_000f64)
    } else {
        (t, 1f64)
    };
    num.parse::<f64>().map(|n| (n * mul) as i64).unwrap_or(0)
}

/// 角标 "全20集" / "更新至12集" → (是否完结, 集数)
fn parse_badge(s: &str) -> (bool, i64) {
    let finished = s.contains('全') || s.contains("完结");
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    let count = digits.parse::<i64>().unwrap_or(0);
    (finished, count)
}

fn parse_cards(html: &str) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in CARD_RE.find_iter(html) {
        let card = m.as_str();
        let Some(href) = HREF_RE.captures(card) else {
            continue;
        };
        let slug = href[1].to_string();
        let id = remember(&slug);

        let title = TITLE_RE
            .captures(card)
            .map(|c| strip_tags(&c[1]))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let cover = IMG_RE
            .captures(card)
            .map(|c| abs_url(&c[1]))
            .unwrap_or_default();
        let badge = BADGE_RE
            .captures(card)
            .map(|c| strip_tags(&c[1]))
            .unwrap_or_default();
        let (finished, count) = parse_badge(&badge);

        // 标签：dm-tag 链接里剔掉角标
        let tags: Vec<String> = TAG_RE
            .captures_iter(card)
            .map(|c| strip_tags(&c[1]))
            .filter(|t| !t.is_empty() && !t.contains('集') && !t.contains("更新"))
            .take(3)
            .collect();

        if out.iter().any(|v| v["id"] == json!(id)) {
            continue; // 首页会出现重复卡片
        }
        out.push(json!({
            "id": id,
            "title": title,
            "cover": cover,
            "description": "",
            "tags": tags,
            "score": 0,
            "episode_count": count,
            "total_episodes": count,
            "duration": "",
            "hot": parse_heat(
                HEAT_RE
                    .captures(card)
                    .map(|c| c[1].to_string())
                    .unwrap_or_default()
                    .as_str()
            ),
            "like_count": 0,
            "collect_count": 0,
            "comment_count": 0,
            "is_finished": finished,
            "is_original": 1,
            "created_at": "",
            "author": { "id": -2, "name": "麻豆短剧" }
        }));
    }
    out
}

/// 列表：`/` 与 `/page/{n}/`
pub async fn feed(page: u32, size: u32) -> Result<Value, String> {
    let path = if page <= 1 {
        "/".to_string()
    } else {
        format!("/page/{page}/")
    };
    let html = get_html(&path).await?;
    let mut items = parse_cards(&html);
    let total = items.len();
    if size > 0 && items.len() > size as usize {
        items.truncate(size as usize);
    }
    Ok(json!({
        "items": items,
        "pagination": {
            "page": page,
            "pages": if total == 0 { page } else { page + 1 },
            "size": size,
            "total": total,
        }
    }))
}

/// 详情：解析 h1 / og / 集数
pub async fn detail(id: i64) -> Result<Value, String> {
    let slug = lookup(id)?;
    let html = get_html(&format!("/series/details/{slug}.html")).await?;

    let title = H1_RE
        .captures(&html)
        .map(|c| strip_tags(&c[1]))
        .filter(|s| !s.is_empty())
        .or_else(|| OG_TITLE_RE.captures(&html).map(|c| strip_tags(&c[1])))
        .unwrap_or_default();
    let description = OG_DESC_RE
        .captures(&html)
        .map(|c| c[1].to_string())
        .unwrap_or_default();
    let cover = OG_IMAGE_RE
        .captures(&html)
        .map(|c| abs_url(&c[1]))
        .unwrap_or_default();

    let max_ep = EP_RE
        .captures_iter(&html)
        .filter_map(|c| c[1].parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    let badge = BADGE_RE
        .captures(&html)
        .map(|c| strip_tags(&c[1]))
        .unwrap_or_default();
    let (finished, badge_count) = parse_badge(&badge);
    let count = max_ep.max(badge_count as u32);

    let eps: Vec<Value> = (1..=count)
        .map(|n| {
            json!({
                "ep_num": n,
                "title": format!("第{n}集"),
                "duration": 0,
                "status": 1
            })
        })
        .collect();

    Ok(json!({
        "id": id,
        "title": title,
        "description": description,
        "cover": cover,
        "tags": [],
        "score": 0,
        "episode_count": eps.len(),
        "total_episodes": eps.len(),
        "episodes": eps,
        "counts": { "collect": 0, "comment": 0, "hot": 0, "like": 0 },
        "author": { "id": -2, "name": "麻豆短剧", "is_following": false },
        "interaction": { "collected": false, "liked": false },
        "is_finished": finished,
        "is_original": 1
    }))
}

/// 播放：直接给站点自己的 m3u8；第 2 集起常见 402（付费锁定），提前探测给出可读提示
pub async fn play(id: i64, ep: u32) -> Result<Value, String> {
    let slug = lookup(id)?;
    let base = slug.split('-').next().unwrap_or(&slug).to_string();
    if base.is_empty() {
        return Err("播放地址解析失败".to_string());
    }
    let url = format!("{MEDIA}/play/{base}/{ep}.m3u8");
    if let Err(e) = crate::net::fetch_bytes(&url).await {
        if e.contains("402") {
            return Err("该集需要付费/登录后观看（上游 402）".to_string());
        }
        if e.contains("404") {
            return Err("该集播放地址不存在".to_string());
        }
        return Err(e);
    }
    Ok(json!({
        "id": id,
        "ep_num": ep,
        "title": format!("第{ep}集"),
        "duration": 0,
        "video_url": url,
    }))
}

/* ───────────────────────── 命令 ───────────────────────── */

#[tauri::command]
pub async fn api_mdu_feed(page: u32, size: u32) -> Result<Value, String> {
    feed(page, size).await
}

#[tauri::command]
pub async fn api_mdu_video(id: i64) -> Result<Value, String> {
    detail(id).await
}

#[tauri::command]
pub async fn api_mdu_play(id: i64, ep: u32) -> Result<Value, String> {
    play(id, ep).await
}
