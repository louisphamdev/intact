//! The dashboard, its icons and the OpenAPI document, which are part of the binary.

use std::sync::Arc;

use super::Api;
use super::http::{Req, Writer};

macro_rules! web {
    ($file:expr) => {
        include_bytes!(concat!("../../../../internal/web/", $file))
    };
}

macro_rules! icon {
    ($file:expr) => {
        ($file, web!(concat!("icons/", $file)) as &[u8])
    };
}

const ICONS: [(&str, &[u8]); 10] = [
    icon!("antigravity.png"),
    icon!("claude.png"),
    icon!("cloudflare-ai.png"),
    icon!("codex.png"),
    icon!("github.png"),
    icon!("groq.png"),
    icon!("nvidia.png"),
    icon!("openrouter.png"),
    icon!("typesafe.png"),
    icon!("zencore.png"),
];

async fn send(w: &mut Writer, kind: &str, cache: &str, body: &[u8]) {
    w.set("Content-Type", kind);
    w.set("Cache-Control", cache);
    let _ = w.write(body).await;
}

const ONE_DAY: &str = "public, max-age=86400";

impl Api {
    /// The page is not cached: it carries the JavaScript of its build, and a stale one would keep the old
    /// behavior after an upgrade.
    pub async fn dashboard(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        send(w, "text/html; charset=utf-8", "no-store", web!("index.html")).await;
    }

    /// The logo of a provider.
    pub async fn icon(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let name = r.var("name").rsplit('/').next().unwrap_or("");
        match ICONS.iter().find(|(file, _)| *file == name) {
            Some((_, png)) => send(w, "image/png", ONE_DAY, png).await,
            None => w.plain_error(404, "404 page not found").await,
        }
    }

    /// The favicons need no session, so the login page and the browser's own /favicon.ico request get them too.
    pub async fn site_icon(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let (kind, body): (_, &[u8]) = match r.path.as_str() {
            "/favicon.svg" => ("image/svg+xml", web!("favicon.svg")),
            "/favicon.ico" => ("image/x-icon", web!("favicon.ico")),
            _ => ("image/png", web!("apple-touch-icon.png")),
        };
        send(w, kind, ONE_DAY, body).await;
    }

    pub async fn openapi(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        w.set("Content-Type", "application/json");
        let _ = w.write(include_bytes!("../../../../internal/httpapi/openapi.json")).await;
    }
}
