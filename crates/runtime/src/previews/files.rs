//! The files host, `<session>-files.<domain>` (ADR 34): the files a session showed, at `/<shown id>/<file name>`, for
//! the pane and "open in new tab". It serves exactly those files, not their neighbours: a page's relative link to
//! `style.css` beside it finds nothing. Each comes with its type where a browser shows it (raster images, SVG, HTML,
//! PDF, text), anything else as an attachment, and always with the preview policy. Reads are `show_user`'s, live while
//! the pod is up and from the copy while it's down, so a parked session's files still open here. It also serves the
//! owner the files of the session's publications' snapshots under review (`/published/<snapshot>/<path>`, ADR 34,
//! 2026-12-22).

use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;
use uuid::Uuid;

use super::{Login, Previews, escape, page, proxy};
use crate::shown::{Serve, respond_with};

/// `GET /<shown id>/<file name>` on the files host, for the login's session.
pub async fn serve(previews: &Previews, login: &Login, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if let Some(rest) = request
        .uri()
        .path()
        .strip_prefix(crate::publications::REVIEW_PREFIX)
    {
        let reviewed = crate::publications::review_file(
            &previews.0.db,
            previews.0.blobs.as_ref(),
            &login.owner,
            login.session_id,
            &login.ui_origin,
            crate::publications::request_origin(request.headers(), request.uri()).as_deref(),
            rest,
        )
        .await;
        let mut response = match reviewed {
            Ok(Some(response)) => response,
            Ok(None) => return not_here(login),
            Err(e) => {
                tracing::warn!(session = %login.session_id, error = %e, "reviewing a publication's snapshot");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        if request.method() == Method::HEAD {
            *response.body_mut() = axum::body::Body::empty();
        }
        return response;
    }
    let Some((id, name)) = named(request.uri().path()) else {
        return not_here(login);
    };
    // The name is the record's own, checked before any read: a page's links to files beside it name its shown id, and
    // each would otherwise read the page again.
    match sloppod_db::shown::get(&previews.0.db, login.session_id, id).await {
        Ok(Some(record)) if record.path.rsplit('/').next() == Some(name.as_str()) => {}
        Ok(_) => return not_here(login),
        Err(e) => return super::failed(e),
    }
    let shown = &previews.0.shown;
    let served = match shown
        .open(&login.owner, login.session_id, id, Serve::Pane)
        .await
    {
        Ok(served) => served,
        Err(e) => {
            let status = e.kind.status();
            let title = match status {
                StatusCode::GONE => "The agent took this file back",
                StatusCode::NOT_FOUND => "No such file",
                StatusCode::SERVICE_UNAVAILABLE => "This file can't be opened now",
                _ => "This file can't be opened",
            };
            return page(
                login,
                status,
                title,
                &format!("<p>{}</p>", escape(&e.message)),
                false,
            );
        }
    };
    previews.touch(login.session_id).await;
    let mut response = respond_with(served, Serve::Pane, &proxy::policy(&login.ui_origin));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if request.method() == Method::HEAD {
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}

/// The shown id and file name a path names, `/<id>/<name>`, the name percent-decoded.
fn named(path: &str) -> Option<(Uuid, String)> {
    let (id, name) = path.strip_prefix('/')?.split_once('/')?;
    let id = id.parse().ok()?;
    let name = percent_decode_str(name).decode_utf8().ok()?;
    (!name.is_empty() && !name.contains('/')).then(|| (id, name.into_owned()))
}

fn not_here(login: &Login) -> Response {
    page(
        login,
        StatusCode::NOT_FOUND,
        "No such file",
        "<p>This host serves only the files the session showed, each on its own. A page that needs files beside it \
         should be served on a port instead.</p>",
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_names_a_shown_id_and_its_file_name() {
        let id = Uuid::new_v4();
        assert_eq!(
            named(&format!("/{id}/chart%20one.svg")),
            Some((id, "chart one.svg".into()))
        );
        assert_eq!(named(&format!("/{id}/")), None);
        assert_eq!(named(&format!("/{id}/a/b.html")), None);
        assert_eq!(named(&format!("/{id}/a%2Fb.html")), None);
        assert_eq!(named("/not-an-id/x.html"), None);
        assert_eq!(named("/"), None);
    }
}
