//! Validation, defaults and atomic persistence of the administrator's settings.
use super::*;

/// Settings the panel may read. Secrets are deliberately excluded: the client can
/// set the GeoIP license key but never read it back.
const READABLE_SETTINGS: &[&str] = &[
    "site_name",
    "site_description",
    "public_page",
    "billing_public",
    "auto_join_ping",
    "geoip_provider",
    "geoip_account_id",
    "cf_connecting_ip",
    "trust_private_xff",
    "trusted_proxies",
    "retention_metrics_days",
    "retention_ping_days",
    "theme",
    "github_proxy",
    // What the status page shows. Kept beside the theme it decorates so the
    // panel's theme section owns the whole picture.
    "bg_enabled",
    "bg_desktop",
    "bg_mobile",
    "bg_opacity",
    "bg_blur",
    "bg_fit",
    "bg_position",
    "card_opacity",
    "card_blur",
    "content_width",
    "logo_url",
    "cost_public",
    "show_busiest",
    "show_swap",
    "show_speed",
    "show_billing",
    "ip_capsule",
    "expiring_group",
    "region_group",
    "flags_cdn",
    "fx_api",
];

pub async fn settings(_: Admin, State(app): State<Shared>) -> Json<Value> {
    let mut out = serde_json::Map::new();
    // Read the version first. A concurrent save can make this version
    // stale, but never makes an old form look current.
    out.insert(
        "settings_revision".into(),
        json!(app.db.get("settings_revision").unwrap_or_else(|| "0".into())),
    );
    for key in READABLE_SETTINGS {
        out.insert((*key).to_owned(), json!(app.db.get(key).unwrap_or_default()));
    }
    // Keys with defaults that also reject the empty string: `setting_error`
    // below refuses "" and `save_settings` writes nothing when any key fails,
    // so a hub where one was never set returned "" here and then rejected the
    // entire settings form, naming a field that was never edited. The readers
    // already hold the defaults `prune` and the data page use, so they answer
    // here as well.
    out.insert(
        "billing_public".into(),
        json!(if app.db.get("billing_public").as_deref() == Some("on") { "on" } else { "off" }),
    );
    out.insert("public_page".into(), json!(if app.public_page() { "on" } else { "off" }));
    out.insert("retention_metrics_days".into(), json!(app.db.retention_metrics_days().to_string()));
    out.insert("retention_ping_days".into(), json!(app.db.retention_ping_days().to_string()));
    out.insert(
        "auto_join_ping".into(),
        json!(if app.db.get("auto_join_ping").as_deref() == Some("on") { "on" } else { "off" }),
    );
    out.insert("cf_connecting_ip".into(), json!(if crate::auth::trust_cf_ip(&app) { "on" } else { "off" }));
    out.insert(
        "trust_private_xff".into(),
        json!(if crate::auth::trust_private_xff(&app) { "on" } else { "off" }),
    );
    out.insert("geoip_provider".into(), json!(crate::geo::provider(&app).to_string()));
    out.insert("totp_set".into(), json!(crate::auth::totp_bound(&app)));
    out.insert(
        "emergency_password_set".into(),
        json!(app.db.get("emergency_password_hash").is_some_and(|v| !v.is_empty())),
    );
    out.insert(
        "geoip_license_key_set".into(),
        json!(app.db.get("geoip_license_key").is_some_and(|v| !v.is_empty())),
    );
    if let Some((updated, size)) = crate::geo::database_state(&app) {
        out.insert("geoip_updated".into(), json!(updated));
        out.insert("geoip_size".into(), json!(size));
    }
    // Do not expose an expired registration key in settings reads.
    let until = app.db.get("register_until").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    if Utc::now().timestamp() < until {
        out.insert("register_key".into(), json!(app.db.get("register_key").unwrap_or_default()));
        out.insert("register_until".into(), json!(until.to_string()));
    } else {
        out.insert("register_key".into(), json!(""));
        out.insert("register_until".into(), json!("0"));
    }
    crate::notify::settings(&app, &mut out);
    Json(Value::Object(out))
}

/// Validates a single HTTPS URL without control characters or whitespace.
fn valid_https_url(value: &str) -> bool {
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    reqwest::Url::parse(value).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some())
}

/// Validates a `light|dark` background image setting: empty, or 1-2 segments
/// separated by `|`, where each non-empty segment is a valid `https://` URL.
fn valid_bg_urls(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    if value.chars().count() > 500 {
        return false;
    }
    let parts: Vec<&str> = value.split('|').collect();
    if parts.len() > 2 || parts.iter().all(|p| p.is_empty()) {
        return false;
    }
    parts.iter().all(|p| p.is_empty() || valid_https_url(p))
}

fn valid_github_proxy(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(value) else { return false };
    if url.scheme() != "https" || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    !bare.parse::<std::net::IpAddr>().is_ok_and(crate::notify::forbidden_ip)
}

pub(super) fn setting_error(app: &App, key: &str, value: &Value) -> Option<String> {
    // Settings are stored as text. A caller sending the natural JSON type --
    // `{"public_page": false}`, `{"retention_days": 7}` -- was formerly skipped by
    // a bare `continue`, so nothing was written while the response reported
    // success.
    let Some(value) = value.as_str() else { return Some(format!("{key} must be a string")) };
    match key {
        "theme" if !crate::frontend::selectable(app, value) => Some("theme is not installed".into()),
        // Housekeeping clamps whatever it reads, so an unparsable value would be
        // stored, echoed back, and silently mean 7 days indefinitely.
        "retention_metrics_days" | "retention_ping_days"
            if !value.parse::<i64>().is_ok_and(|d| (1..=3_650).contains(&d)) =>
        {
            Some("retention days must be a number from 1 to 3650".into())
        }
        // Read as on unless it is exactly "off", so a value that is neither
        // would be stored, read back as a setting that was made, and leave the
        // status page public for whoever meant to close it.
        "billing_public" if !matches!(value, "on" | "off") => Some("请选择是否公开账单".into()),
        "public_page" if !matches!(value, "on" | "off") => Some("public_page must be on or off".into()),
        "auto_join_ping" if !matches!(value, "on" | "off") => Some("auto join must be on or off".into()),
        "cf_connecting_ip" if !matches!(value, "on" | "off") => {
            Some("cf_connecting_ip must be on or off".into())
        }
        // Addresses and networks whose X-Forwarded-For the hub reads, checked
        // entry by entry: each one grants a slice of the trust the per-address
        // lockout stands on, so a half-parsed entry must not stand at all.
        "trusted_proxies" if !crate::auth::trusted_proxies_valid(value) => Some(
            "trusted proxies must be addresses or networks, like 172.18.0.4 or 10.0.0.0/24, comma-separated"
                .into(),
        ),
        "geoip_provider" if !matches!(value, "ipinfo" | "maxmind" | "dbip") => {
            Some("geoip provider must be ipinfo, maxmind or dbip".into())
        }
        "geoip_account_id" if !value.is_empty() && !value.bytes().all(|b| b.is_ascii_digit()) => {
            Some("geoip account id must be digits".into())
        }
        "site_name" if value.chars().count() > 64 => Some("site name must fit in 64 characters".into()),
        "site_description" if value.chars().count() > 200 => {
            Some("site description must fit in 200 characters".into())
        }
        // The hub fetches this URL itself, so it must be one: a scheme it cannot
        // speak turns every agent download into a 502 that says nothing about the
        // setting responsible.
        //
        // https only. What returns from this host is the agent binary, which
        // `install.sh` writes to /opt/monitor and starts on every node provisioned
        // here; over http:// anyone on the path between the hub and the mirror
        // chooses that binary, while the node still sees a valid TLS connection to
        // the hub.
        "github_proxy" if !valid_github_proxy(value) => Some(
            "GitHub proxy must be a valid https:// URL and cannot target cloud metadata addresses".into(),
        ),
        "current_password" => None,
        "admin_password" if value.chars().count() < 12 => {
            Some("password must be at least 12 characters".into())
        }
        "admin_password" => None,
        // The recovery credential gets the same floor: it bypasses the second
        // factor, so a weak one would spend that strength twice over.
        "emergency_password" if !value.is_empty() && value.chars().count() < 12 => {
            Some("emergency password must be at least 12 characters, or empty to clear".into())
        }
        "emergency_password" => None,
        // ---- what the status page shows: the theme's display settings ----
        "bg_enabled" | "cost_public" | "show_busiest" | "show_swap" | "show_speed" | "show_billing"
        | "ip_capsule" | "expiring_group" | "region_group" | "trust_private_xff" | "flags_cdn" | "fx_api"
            if !matches!(value, "on" | "off") =>
        {
            Some(format!("{key} must be on or off"))
        }
        // The visitor's browser fetches the picture, not the hub, so on an
        // https page both light and dark links (if `light|dark`) must be https.
        "bg_desktop" | "bg_mobile" if !valid_bg_urls(value) => {
            Some("背景图链接必须以 https:// 开头（支持 亮色|暗色）且不超过 500 字符".into())
        }
        "bg_opacity" if !value.parse::<u8>().is_ok_and(|v| v <= 100) => {
            Some("bg_opacity must be a number from 0 to 100".into())
        }
        "bg_blur" if !value.parse::<u8>().is_ok_and(|v| v <= 20) => {
            Some("bg_blur must be a number from 0 to 20".into())
        }
        "bg_fit" if !matches!(value, "cover" | "contain") => Some("bg_fit must be cover or contain".into()),
        // The object-position the picture is fitted from: `cover,top` keeps the
        // top of a portrait the crop would otherwise take from the middle.
        "bg_position" if !matches!(value, "center" | "top" | "bottom" | "left" | "right") => {
            Some("bg_position must be one of center, top, bottom, left, right".into())
        }
        // A page narrower than the smallest laptop helps nobody, and wider than
        // the largest common monitor cannot exist.
        "content_width" if !value.parse::<u16>().is_ok_and(|v| (1000..=2560).contains(&v)) => {
            Some("content_width must be a number from 1000 to 2560".into())
        }
        // Fetched by the visitor's browser like the background pictures.
        "logo_url" if !(value.is_empty() || (valid_https_url(value) && value.chars().count() <= 500)) => {
            Some("Logo 链接必须以 https:// 开头且不超过 500 字符".into())
        }
        // The frost sliders' whole span is the operator's call: taken together
        // a near-zero opacity and blur leave the picture plainly visible
        // through the cards, which is a look some operators want. The text
        // still has to sit on something, so only the blur keeps no floor of
        // its own beyond the panel's own 0.
        "card_opacity" if !value.parse::<u8>().is_ok_and(|v| v <= 100) => {
            Some("card_opacity must be a number from 0 to 100".into())
        }
        "card_blur" if !value.parse::<u8>().is_ok_and(|v| v <= 64) => {
            Some("card_blur must be a number from 0 to 64".into())
        }
        k if k.starts_with("notify_") => crate::notify::setting_error(k, value),
        k if READABLE_SETTINGS.contains(&k) || k == "geoip_license_key" => None,
        _ => Some(format!("unknown setting: {key}")),
    }
}

pub async fn save_settings(
    _: Admin,
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(map) = body.as_object() else { return bad("expected an object") };
    for (key, value) in map {
        if let Some(message) = setting_error(&app, key, value) {
            return bad(&message);
        }
    }
    let changing_main = map.contains_key("admin_password");
    let changing_recovery = map.contains_key("emergency_password");
    if changing_main || changing_recovery {
        let current = map.get("current_password").and_then(Value::as_str);
        if let Some(resp) = crate::auth::confirm_password(&app, &headers, current).await {
            return resp;
        }
    }

    // Prepare every derived value (including off-thread Argon2 hashes) before
    // writing a single row, and drop sessions only after all settings succeed
    // so a failing write can never sign out the caller without issuing a cookie.
    let mut writes: Vec<(String, String)> = Vec::with_capacity(map.len() + 1);
    for (key, value) in map {
        if key == "current_password" {
            continue;
        }
        let value = value.as_str().unwrap_or_default();
        if key == "admin_password" {
            let hashed = match crate::auth::hash_password_async(value.to_owned()).await {
                Ok(h) => h,
                Err(e) => return fail(e),
            };
            writes.push(("admin_password_hash".into(), hashed));
            writes.push(("initial_password_active".into(), "off".into()));
            // Rotating the main password retires any old recovery password
            // unless the same request explicitly sets a new one.
            if !changing_recovery {
                writes.push(("emergency_password_hash".into(), String::new()));
            }
            continue;
        }
        if key == "emergency_password" {
            let hashed = if value.is_empty() {
                String::new()
            } else {
                match crate::auth::hash_password_async(value.to_owned()).await {
                    Ok(h) => h,
                    Err(e) => return fail(e),
                }
            };
            writes.push(("emergency_password_hash".into(), hashed));
            continue;
        }
        writes.push((key.clone(), value.to_owned()));
    }
    let expected = headers.get("x-settings-revision").map(|v| v.to_str().unwrap_or(""));
    let replacement = if changing_main {
        let ip = client_ip(
            trust_cf_ip(&app),
            trust_private_xff(&app),
            &trusted_proxies(&app),
            &headers,
            peer.ip(),
        );
        let token = random_token();
        let age = crate::auth::SESSION_DAYS * 86400;
        Some((
            crate::auth::sha256(&token),
            Utc::now().timestamp() + age,
            ip.to_string(),
            crate::auth::set_cookie(crate::auth::COOKIE, &token, age, app.secure_cookies(&headers)),
        ))
    } else {
        None
    };
    let session = replacement.as_ref().map(|(hash, expires, ip, _)| (hash.as_str(), *expires, ip.as_str()));
    match app.db.apply_settings(&writes, expected, session) {
        Err(err) => return fail(err),
        Ok(false) => return (StatusCode::CONFLICT, "设置已在其他页面更新，请刷新后重新编辑").into_response(),
        Ok(true) => {}
    }
    let reissued = replacement.map(|(_, _, _, cookie)| cookie).unwrap_or_default();
    // A display setting saved from the status page is on the page on its next
    // read: the facts `/api/me` serves are not left a second behind.
    invalidate_snapshot(&app);
    with_cookies(Json(json!({"ok": true})), [reissued])
}
