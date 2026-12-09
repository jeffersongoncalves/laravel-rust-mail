//! `GET /mail/preview/mail-log/{id}` and `/mail/preview/template/{id}?locale=` (PHP
//! `PreviewController`), signed unless `preview_signed_urls` is off.

use laravel::http::{Request, Response};
use laravel::routing::RouteHandler;
use laravel::str::Uuid;
use serde_json::Map;

use crate::config;
use crate::models::{MailLog, MailTemplate};
use crate::tracking::query;

pub(crate) fn url_for<H, T>(handler: H, id: Uuid) -> laravel::Result<Option<String>>
where
    H: RouteHandler<T>,
{
    let cfg = config();
    if !cfg.preview_enabled {
        return Ok(None);
    }
    let url = if cfg.preview_signed_urls {
        laravel::url::signed_route(handler, id)?
    } else {
        laravel::url::route(handler, id)?
    };
    Ok(Some(url))
}

fn guard(request: &Request, id: &str) -> laravel::Result<Uuid> {
    let cfg = config();
    if !cfg.preview_enabled {
        return Err(laravel::abort(404));
    }
    if cfg.preview_signed_urls && !request.has_valid_signature() {
        return Err(laravel::abort_with(403, "Invalid signature."));
    }
    id.parse::<Uuid>().map_err(|_| laravel::abort(404))
}

fn html(body: String) -> Response {
    Response::new(body).with_headers([("content-type", "text/html; charset=utf-8")])
}

/// The logged HTML body.
///
/// # Errors
///
/// `404` when previews are off or the log doesn't exist, `403` for a bad signature.
pub async fn show_mail_log(request: Request) -> laravel::Result<Response> {
    let id = guard(&request, request.route("id").unwrap_or_default())?;
    let log = MailLog::find_or_fail(id).await?;
    Ok(html(log.html_body.unwrap_or_else(|| {
        "<p>No HTML body available.</p>".into()
    })))
}

/// The template rendered with its variables' examples.
///
/// # Errors
///
/// `404` when previews are off or the template doesn't exist, `403` for a bad signature.
pub async fn show_template(request: Request) -> laravel::Result<Response> {
    let id = guard(&request, request.route("id").unwrap_or_default())?;
    let template = MailTemplate::find_or_fail(id).await?;
    let locale = query(&request, "locale");
    Ok(html(template.preview(&Map::new(), locale.as_deref())?.html))
}
