//! "Open in …" handlers (ADR 34, 2026-12-23): apps a shown file opens in from its card, which fetch it from a URL. A
//! handler is a name, the files it takes and a URL template whose `{url}` is the file's link; the runtime ships some
//! (the slicers) and the owner adds their own in Settings. Opening a file publishes it as it is now at a link of its
//! own, apart from the file's public link if it has one, answering as many requests as the app makes and lasting
//! minutes ([`OPEN_FOR`]); the UI puts that link into the template and navigates to the URL.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::Utc;
use serde::Deserialize;
use sloppod_db::open_handlers::{self as records, Handler};
use sloppod_protocol::api;
use uuid::Uuid;

use super::{Expiry, Opening};
use crate::AppState;
use crate::api::ApiError;
use crate::users::User;

/// How long a link made to open a file in an app lasts, if the app never fetches it.
pub const OPEN_FOR: chrono::Duration = chrono::Duration::minutes(10);

/// The 3D model formats the slicers open.
const MODELS: &[&str] = &["3mf", "stl", "step", "stp", "obj"];

struct Builtin {
    id: &'static str,
    name: &'static str,
    accepts: &'static [&'static str],
    template: &'static str,
    hint: &'static str,
    /// Both fetch the file with one GET, and again only to retry one that failed or to resume a paused download.
    views: u32,
}

const BUILTIN: &[Builtin] = &[
    Builtin {
        id: "orcaslicer",
        name: "OrcaSlicer",
        accepts: MODELS,
        template: "orcaslicer://open?file={url}",
        hint: "Needs OrcaSlicer installed, with a download folder set in its preferences.",
        views: 1,
    },
    Builtin {
        id: "bambustudio",
        name: "Bambu Studio",
        accepts: MODELS,
        template: "bambustudio://open?file={url}",
        hint: "Needs Bambu Studio installed; it asks before downloading from a site it doesn't know.",
        views: 1,
    },
];

fn builtin(handler: &Builtin) -> api::OpenHandler {
    api::OpenHandler {
        id: handler.id.into(),
        name: handler.name.into(),
        accepts: handler.accepts.iter().map(|a| (*a).to_owned()).collect(),
        template: handler.template.into(),
        hint: Some(handler.hint.into()),
        views: handler.views,
        builtin: true,
    }
}

fn to_api(handler: &Handler) -> api::OpenHandler {
    api::OpenHandler {
        id: handler.id.to_string(),
        name: handler.name.clone(),
        accepts: handler.accepts.clone(),
        template: handler.template.clone(),
        hint: handler.hint.clone(),
        views: handler.views.max(1) as u32,
        builtin: false,
    }
}

/// The schemes a template can't use: the browser runs or reads them itself, rather than handing them to an app, or
/// (`http`) the link would cross the network in the clear.
const REFUSED_SCHEMES: &[&str] = &[
    "javascript",
    "data",
    "vbscript",
    "file",
    "blob",
    "about",
    "filesystem",
    "view-source",
    "http",
    "ws",
    "wss",
];

/// The most views an owner's handler can be given: an app that fetches more often than that for one opening isn't one
/// a one-time link suits.
const MAX_HANDLER_VIEWS: u32 = 10;

/// Checks a URL template: an app's own scheme, or an `https` web app, with `{url}` after its host, so the link can't
/// choose where it goes.
pub fn check_template(template: &str) -> Result<(), String> {
    if template.len() > 2048 {
        return Err("the URL is at most 2048 characters".into());
    }
    if template
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("the URL has no spaces".into());
    }
    let Some(at) = template.find("{url}") else {
        return Err("the URL needs `{url}` where the file's link goes".into());
    };
    let before = &template[..at];
    let Some((scheme, rest)) = before.split_once(':') else {
        return Err("the URL starts with a scheme, such as `orcaslicer:` or `https:`".into());
    };
    let mut chars = scheme.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return Err("the URL starts with a scheme, such as `orcaslicer:` or `https:`".into());
    }
    let scheme = scheme.to_ascii_lowercase();
    if REFUSED_SCHEMES.contains(&scheme.as_str()) {
        return Err(format!(
            "a `{scheme}:` URL can't be a handler: use an app's own scheme, or an `https:` web app"
        ));
    }
    if scheme == "https" {
        let host = rest
            .strip_prefix("//")
            .and_then(|r| r.find(['/', '?', '#']).map(|end| &r[..end]))
            .filter(|h| !h.is_empty());
        let parsed = host.and_then(|h| url::Url::parse(&format!("https://{h}/")).ok());
        if parsed.is_none_or(|u| u.host_str().is_none() || !u.username().is_empty()) {
            return Err(
                "an `https:` URL names its host, then a path, before `{url}`: e.g. `https://app.diagrams.net/#U{url}`"
                    .into(),
            );
        }
    }
    Ok(())
}

/// What a handler takes, normalized: extensions in lowercase without the dot, or media types (`image/*` for any image).
pub fn check_accepts(accepts: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for entry in accepts {
        let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        let token = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        };
        let ok = match entry.split_once('/') {
            Some((ty, sub)) => token(ty) && (sub == "*" || token(sub)),
            None => entry.len() <= 16 && entry.bytes().all(|b| b.is_ascii_alphanumeric()),
        };
        if !ok {
            return Err(format!(
                "`{entry}` isn't a file extension (`stl`) or a media type (`model/3mf`, `image/*`)"
            ));
        }
        if !out.contains(&entry) {
            out.push(entry);
        }
    }
    if out.is_empty() || out.len() > 32 {
        return Err("a handler takes 1 to 32 extensions or types".into());
    }
    Ok(out)
}

/// `GET /api/v1/handlers`: the built-in handlers, then the owner's.
pub async fn list_api(
    State(state): State<AppState>,
    User(user): User,
) -> Result<Json<Vec<api::OpenHandler>>, ApiError> {
    let mut handlers: Vec<api::OpenHandler> = BUILTIN.iter().map(builtin).collect();
    handlers.extend(records::list(&state.db, &user).await?.iter().map(to_api));
    Ok(Json(handlers))
}

#[derive(Debug, Deserialize)]
pub struct NewHandler {
    name: String,
    accepts: Vec<String>,
    template: String,
    #[serde(default)]
    hint: Option<String>,
    #[serde(default)]
    views: Option<u32>,
}

/// `POST /api/v1/handlers`: adds one of the owner's.
pub async fn add_api(
    State(state): State<AppState>,
    User(user): User,
    Json(body): Json<NewHandler>,
) -> Result<(StatusCode, Json<api::OpenHandler>), ApiError> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(ApiError::invalid("a handler's name is 1 to 60 characters"));
    }
    let template = body.template.trim();
    check_template(template).map_err(ApiError::invalid)?;
    let accepts = check_accepts(&body.accepts).map_err(ApiError::invalid)?;
    let hint = body
        .hint
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned);
    if hint.as_ref().is_some_and(|h| h.chars().count() > 200) {
        return Err(ApiError::invalid("a hint is at most 200 characters"));
    }
    let views = body.views.unwrap_or(1);
    if !(1..=MAX_HANDLER_VIEWS).contains(&views) {
        return Err(ApiError::invalid(format!(
            "`views` is how many requests the app makes for a file, 1 to {MAX_HANDLER_VIEWS}"
        )));
    }
    let handler = Handler {
        id: Uuid::now_v7(),
        owner: user,
        name: name.to_owned(),
        accepts,
        template: template.to_owned(),
        hint,
        views: views as i32,
        created_at: Utc::now(),
    };
    records::add(&state.db, &handler).await?;
    Ok((StatusCode::CREATED, Json(to_api(&handler))))
}

/// `DELETE /api/v1/handlers/{id}`: removes one of the owner's; the built-in ones stay.
pub async fn remove_api(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if BUILTIN.iter().any(|b| b.id == id) {
        return Err(ApiError::invalid("a built-in handler can't be removed"));
    }
    let id: Uuid = id
        .parse()
        .map_err(|_| ApiError::not_found("no such handler"))?;
    match records::remove(&state.db, &user, id).await? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::not_found("no such handler")),
    }
}

#[derive(Debug, Deserialize)]
pub struct OpenBody {
    handler: String,
}

/// `POST /api/v1/sessions/{id}/shown/{shown}/open`: publishes a shown file as it is now, to open in a handler's app,
/// at a link of its own that answers the handler's views and lasts [`OPEN_FOR`]. The file's public link, if it has one,
/// is left as it is. The owner's own action, like Publish from the card, so no proposal.
pub async fn open_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, shown)): Path<(Uuid, Uuid)>,
    Json(body): Json<OpenBody>,
) -> Result<Json<api::Publication>, ApiError> {
    let (name, views) = match BUILTIN.iter().find(|b| b.id == body.handler) {
        Some(b) => (b.name.to_owned(), b.views as i32),
        None => {
            let handler = match body.handler.parse::<Uuid>() {
                Ok(id) => records::get(&state.db, &user, id).await?,
                Err(_) => None,
            }
            .ok_or_else(|| ApiError::not_found("no such handler"))?;
            (handler.name, handler.views.max(1))
        }
    };
    super::publish_shown(
        &state,
        &user,
        id,
        shown,
        Expiry::At(Some(Utc::now() + OPEN_FOR)),
        Opening {
            views: Some(views),
            handler: Some(&name),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_are_an_apps_scheme_or_an_https_web_app() {
        for ok in [
            "orcaslicer://open?file={url}",
            "bambustudio://open?file={url}",
            "https://app.diagrams.net/#U{url}",
            "https://viewer.example/open?u={url}&x=1",
        ] {
            assert_eq!(check_template(ok), Ok(()), "{ok}");
        }
        for bad in [
            "orcaslicer://open?file=",
            "javascript:alert({url})",
            "JavaScript:alert({url})",
            "data:text/html,{url}",
            "http://viewer.example/?u={url}",
            "https://{url}",
            "https://{url}/x",
            "https://user@viewer.example/{url}",
            "{url}",
            "1x://{url}",
            "orca slicer://{url}",
        ] {
            assert!(check_template(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn accepts_are_extensions_or_types() {
        assert_eq!(
            check_accepts(&[".STL".into(), "3mf".into(), "image/*".into(), "stl".into()]),
            Ok(vec!["stl".into(), "3mf".into(), "image/*".into()])
        );
        assert!(check_accepts(&[]).is_err());
        assert!(check_accepts(&["a b".into()]).is_err());
        assert!(check_accepts(&["*/*x".into()]).is_err());
    }

    #[test]
    fn the_builtin_templates_pass_their_own_check() {
        for b in BUILTIN {
            assert_eq!(check_template(b.template), Ok(()), "{}", b.id);
        }
    }
}
